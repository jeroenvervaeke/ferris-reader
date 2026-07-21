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

// The OPF metadata parser in [`super`] decodes entities in title/author text
// with the same rules as prose.
pub(super) use tokenize::entity_span;

use alloc::string::String;
use alloc::vec::Vec;

use crate::doc::structured::{self, MAX_BLOCK_TEXT};
use crate::doc::{ImageRef, InlineImage, InlineStyle, MAX_INLINE_IMAGES, OBJECT_REPLACEMENT};
use inline::StyleStack;
use structure::{BlockKind, SkipKind, Structure};
use tokenize::{tag_span, RawTag};

use super::css::Emphasis;

/// A streaming XHTML-to-blocks converter. Feed it chunks with [`push`] and end
/// with [`finish`]; encoded block records are appended to the caller's buffer.
///
/// [`push`]: BlockEmitter::push
/// [`finish`]: BlockEmitter::finish
pub struct BlockEmitter {
    /// The open skip elements, innermost last. A stack (not a single flag) so a
    /// `<style>` nested in `<head>` is still recognised — its text captured into
    /// [`style_buf`](Self::style_buf) — rather than swallowed with the rest of the
    /// head. The innermost skip decides text handling (drop, or capture for
    /// `<style>`).
    skip: heapless::Vec<SkipKind, MAX_SKIP_DEPTH>,
    /// The open inline elements — the styling half of the parse, kept apart from
    /// the block text it decorates.
    styles: StyleStack,
    /// The book's CSS emphasis map, consulted per element so a class-styled or
    /// inline-styled run gets its bold/italic (see [`super::css`]). Augmented in
    /// place by this section's own `<style>` blocks as they are parsed.
    css: Emphasis,
    /// Accumulates the text of the `<style>` element currently open, parsed into
    /// [`css`](Self::css) at its close.
    style_buf: String,
    /// Input carried from a previous `push` that ended mid-token.
    carry: String,
    /// Markup parked by an image-cap stop, split into segments of at most
    /// [`SEAM_STEP`] bytes, consumed FIFO by [`resume`](Self::resume). Small
    /// segments on purpose: parking the post-cap remainder as ONE
    /// content-sized block (up to ~8 KB) was the decode's residual OOM on
    /// figure-dense books (`fail_site=30:7168`) — at the heap trough plenty
    /// of ~1 KB holes survive when no 7 KB one does.
    parked: alloc::collections::VecDeque<String>,
    /// The block currently being accumulated.
    cur: CurBlock,
    /// Images seen in the markup, in document order: the byte offset in the
    /// output record buffer where each belongs, plus its raw `src` href. The
    /// emitter can't decode pixels (it is pure — no storage), so the cache
    /// builder drains these each step, decodes them, and splices the image
    /// records in at the recorded offsets. At most
    /// [`MAX_IMAGES_PER_PUSH`] are collected per push — a figure-dense chunk
    /// parks the rest in the carry ([`backlog`](Self::backlog)) so the
    /// builder's per-step image bookkeeping stays bounded.
    images: Vec<PendingImage>,
    /// Set when a push stopped early at the image cap: the parked segments
    /// hold *complete, consumable* markup (not an incomplete token), so the
    /// driver must [`resume`](Self::resume) before feeding more input.
    capped: bool,
    /// Set for the lifetime of [`finish`](Self::finish): the final flush
    /// consumes everything, so the image cap must not fire while the parked
    /// backlog drains (a capped stop before an unconsumed image tag would
    /// re-park it and spin — images are only drained between build steps,
    /// never inside the final flush).
    finishing: bool,
    /// Set if appending a record failed to allocate; the driver turns it into an
    /// `OutOfMemory` notice (mirroring the OPF parser) rather than panicking.
    error: Option<alloc::collections::TryReserveError>,
}

/// One `<img>`/`<image>` the emitter passed over, for the cache builder to
/// decode and place. A **figure** (an image between blocks) becomes its own
/// [`KIND_IMAGE`](crate::doc::structured) record spliced at `at`; an **inline**
/// image (one mid-paragraph, flowing on the text baseline) is a placeholder slot
/// already written into its paragraph record, and `at` points at that slot's
/// id-field so the builder can patch resolved dimensions in place once decoded.
pub struct PendingImage {
    /// Byte offset into the caller's record buffer: a record boundary (figure)
    /// or an inline slot's id-field (inline).
    pub at: usize,
    /// The tag's `src` / `xlink:href`, exactly as written (resolved later
    /// against the section's directory).
    pub href: String,
    /// Whether this is an inline slot to patch in place (`true`) rather than a
    /// figure record to splice (`false`).
    pub inline: bool,
}

impl BlockEmitter {
    /// A decoder with no CSS emphasis map — semantic emphasis tags only. Used by
    /// the tests and any caller without a stylesheet.
    #[must_use]
    pub fn new() -> Self {
        Self::with_css(Emphasis::default())
    }

    /// A decoder that resolves class/inline emphasis through `css` (the book's
    /// stylesheet map), on top of the semantic emphasis tags.
    #[must_use]
    pub fn with_css(css: Emphasis) -> Self {
        Self {
            skip: heapless::Vec::new(),
            styles: StyleStack::default(),
            css,
            style_buf: String::new(),
            carry: String::new(),
            parked: alloc::collections::VecDeque::new(),
            cur: CurBlock::new(BlockKind::Paragraph),
            images: Vec::new(),
            capped: false,
            finishing: false,
            error: None,
        }
    }

    /// Whether the last push stopped at the per-push image cap with
    /// unconsumed markup parked. The driver must call
    /// [`resume`](Self::resume) (after draining [`take_images`]) instead of
    /// pushing new input, or the backlog would grow past its bound.
    ///
    /// [`take_images`]: Self::take_images
    #[must_use]
    pub fn backlog(&self) -> bool {
        self.capped || !self.parked.is_empty()
    }

    /// Continue consuming the parked backlog (no new input), collecting up to
    /// the image cap again.
    pub fn resume(&mut self, out: &mut Vec<u8>) {
        loop {
            let Some(seg) = self.parked.pop_front() else {
                // No parked segments: the token-seam carry still gets its
                // own chance to make progress (the pre-segmentation path).
                self.push("", out);
                return;
            };
            let before = self.parked.len();
            self.push(&seg, out);
            // A capped stop inside the segment parked its remainder at the
            // back; rotate it to the front — it precedes the still-queued
            // segments in document order.
            let added = self.parked.len().saturating_sub(before);
            if added > 0 {
                self.parked.rotate_right(added);
            }
            if self.capped || self.error.is_some() {
                return;
            }
            if self.parked.is_empty() && self.carry.is_empty() {
                return;
            }
        }
    }

    /// Drain the images seen since the last call, in document order. Offsets
    /// are valid for the same output buffer the caller has been passing to
    /// [`push`](Self::push)/[`finish`](Self::finish), *until* it is next
    /// truncated or appended to — the cache builder drains and splices before
    /// each flush.
    pub fn take_images(&mut self) -> Vec<PendingImage> {
        core::mem::take(&mut self.images)
    }

    /// Feed one chunk of XHTML, appending any completed block records to `out`. A
    /// tag or entity cut by the chunk boundary is buffered until the next `push`.
    pub fn push(&mut self, chunk: &str, out: &mut Vec<u8>) {
        self.capped = false;
        let mut rest = chunk;
        // A token parked from last time spans the chunk seam: give the carry
        // a chance to consume on its own (the `resume` path feeds no new
        // input), then complete the token by feeding *small* char-boundary
        // steps. Reserving the whole chunk into the carry instead (8 KB)
        // was the decode's recurring retry-burner at the heap trough
        // (fail_site=30:8192) — small steps find holes a big block can't,
        // and the loop ends the moment the split token completes.
        if !self.carry.is_empty() {
            let mut buf = core::mem::take(&mut self.carry);
            let consumed = self.run(&buf, out, false);
            // Shift the unconsumed tail down in place — `consumed` is a byte
            // offset `run` advanced to on char boundaries. (A fresh tail
            // string here was a content-sized *infallible* allocation, which
            // panicked the device at the trough.)
            buf.drain(..consumed);
            self.carry = buf;
        }
        while !self.carry.is_empty() && !rest.is_empty() && !self.capped {
            let mut step = rest.len().min(SEAM_STEP);
            while !rest.is_char_boundary(step) {
                step -= 1;
            }
            let piece = rest.get(..step).unwrap_or("");
            if let Err(e) = self.carry.try_reserve(piece.len()) {
                crate::book::inflate::mark_sized(30, piece.len());
                self.error = Some(e);
                return;
            }
            self.carry.push_str(piece);
            rest = rest.get(step..).unwrap_or("");
            let mut buf = core::mem::take(&mut self.carry);
            let consumed = self.run(&buf, out, false);
            buf.drain(..consumed);
            self.carry = buf;
        }
        if self.carry.is_empty() && !self.capped {
            // Common path (and the seam's remainder): lex borrowed and keep
            // only the unconsumed tail — no chunk-sized buffering.
            let consumed = self.run(rest, out, false);
            rest = rest.get(consumed..).unwrap_or("");
        }
        if !rest.is_empty() {
            if self.capped {
                // Everything after an image-cap stop is real markup for
                // `resume` — park it in small segments (see `parked`).
                self.park(rest);
            } else {
                // An incomplete token's tail: it must end up contiguous for
                // the lexer, so it goes to the carry whole. Bounded by
                // MAX_CARRY (the stuck-token dump below), not content-sized.
                if let Err(e) = self.carry.try_reserve(rest.len()) {
                    crate::book::inflate::mark_sized(30, rest.len());
                    self.error = Some(e);
                    return;
                }
                self.carry.push_str(rest);
            }
        }
        // An unterminated `<`/`&` (never-closing tag, binary junk) must not grow
        // the carry without bound: past the cap, emit it as literal text. A
        // carry parked by the image cap is real markup, not a stuck token —
        // never dump it.
        if !self.capped && self.carry.len() > MAX_CARRY {
            let stuck = core::mem::take(&mut self.carry);
            if self.skip.is_empty() {
                self.push_text(&stuck, out);
            }
        }
    }

    /// Flush any buffered input and the final open block at end of document; a
    /// still-incomplete token is treated as complete (best effort on a truncated
    /// document).
    pub fn finish(&mut self, out: &mut Vec<u8>) {
        // Drain the post-cap backlog first, cap disabled (`finishing`): the
        // final flush consumes everything, and nobody drains images mid-way.
        self.finishing = true;
        while let Some(seg) = self.parked.pop_front() {
            if self.error.is_some() {
                break;
            }
            self.push(&seg, out);
        }
        let buf = core::mem::take(&mut self.carry);
        self.run(&buf, out, true);
        self.flush_block(out);
    }

    /// Whether a record append (or a stylesheet parse) ran out of heap during
    /// decoding.
    #[must_use]
    pub fn out_of_memory(&self) -> bool {
        self.error.is_some() || self.css.out_of_memory()
    }

    /// Park post-cap markup for [`resume`](Self::resume), split into
    /// char-boundary segments of at most [`SEAM_STEP`] bytes, each reserved
    /// fallibly. A failure surfaces as the emitter's out-of-memory (already-
    /// parked segments stay queued; the section build aborts and retries).
    fn park(&mut self, mut rest: &str) {
        while !rest.is_empty() {
            if let Err(e) = self.parked.try_reserve(1) {
                crate::book::inflate::mark_sized(30, core::mem::size_of::<String>());
                self.error = Some(e);
                return;
            }
            let mut step = rest.len().min(SEAM_STEP);
            while !rest.is_char_boundary(step) {
                step -= 1;
            }
            let piece = rest.get(..step).unwrap_or("");
            let mut seg = String::new();
            if let Err(e) = seg.try_reserve_exact(piece.len()) {
                crate::book::inflate::mark_sized(30, piece.len());
                self.error = Some(e);
                return;
            }
            seg.push_str(piece);
            self.parked.push_back(seg);
            rest = rest.get(step..).unwrap_or("");
        }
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
                // `next` is a `find`/`len` byte offset — a char boundary — so the
                // text slice and the tail advance are total via `.get`.
                let text = rest.get(..next).unwrap_or("");
                match self.skip.last() {
                    None => self.push_text(text, out),
                    // `<style>` text is captured for CSS, not rendered; other
                    // skipped elements (`<head>`, `<script>`) drop their text.
                    Some(SkipKind::Style) => self.collect_style(text),
                    Some(_) => {}
                }
                consumed += next;
                rest = rest.get(next..).unwrap_or("");
                continue;
            }
            let span = if rest.as_bytes().first() == Some(&b'<') {
                match tag_span(rest, is_final) {
                    Some((len, tag)) => {
                        // Cap the images collected per push: a figure-dense
                        // chunk stops here (mid-stream only — the final flush
                        // consumes everything), leaving the rest of the markup
                        // parked in the carry for `resume`.
                        if !is_final
                            && !self.finishing
                            && self.images.len() >= MAX_IMAGES_PER_PUSH
                            && is_image_tag(&tag)
                            && self.skip.is_empty()
                        {
                            self.capped = true;
                            break;
                        }
                        self.apply_tag(tag, out);
                        len
                    }
                    None => break, // incomplete tag: wait for more input
                }
            } else {
                match entity_span(rest, is_final) {
                    Some((len, decoded)) => {
                        let literal = rest.get(..len).unwrap_or("");
                        match self.skip.last() {
                            None => match decoded {
                                Some(ch) => self.push_char(ch, out),
                                None => self.push_text(literal, out),
                            },
                            // Preserve the literal bytes inside `<style>` (CSS has
                            // no HTML entities, but keep it byte-faithful).
                            Some(SkipKind::Style) => self.collect_style(literal),
                            Some(_) => {}
                        }
                        len
                    }
                    None => break, // incomplete entity: wait for more input
                }
            };
            consumed += span;
            // `span` is a token length ending on a char boundary.
            rest = rest.get(span..).unwrap_or("");
        }
        consumed
    }

    fn apply_tag(&mut self, tag: RawTag, out: &mut Vec<u8>) {
        let RawTag::Element {
            name,
            attrs,
            closing,
            self_closing,
        } = tag
        else {
            return; // comment / doctype / PI: nothing
        };
        // Inside a skipped element, only its own close tag and a *nested* skip
        // element (a `<style>`/`<script>` within `<head>`) change anything.
        if let Some(&top) = self.skip.last() {
            if closing {
                if name.eq_ignore_ascii_case(top.name()) {
                    // A closing `</style>` hands its captured text to the CSS map.
                    if top == SkipKind::Style {
                        // Taking the buffer (rather than clearing it) also
                        // frees its capacity — in-document styles are rare
                        // enough that holding it would only fragment the heap.
                        let mut sheet = core::mem::take(&mut self.style_buf).into_bytes();
                        self.css.parse_into_bytes(&mut sheet);
                    }
                    self.skip.pop();
                }
            } else if !self_closing {
                if let Structure::Skip(kind) = structure::classify(name, false) {
                    let _ = self.skip.push(kind);
                }
            }
            return;
        }
        match structure::classify(name, closing) {
            // A skip element opens a drop/capture region — but a self-closing one
            // (`<script src=… />`) has no content and no close, so it opens nothing.
            Structure::Skip(kind) => {
                if !self_closing {
                    let _ = self.skip.push(kind);
                }
            }
            // A block boundary (open or close) ends the current block and sets
            // the kind of the next one; the writer drops an empty block. Emphasis
            // never crosses the boundary, so any still-open inline span is closed.
            Structure::Block(kind) => {
                self.flush_block(out);
                self.styles.clear();
                self.cur.kind = kind;
                // A block element can itself carry emphasis via a CSS class or
                // inline style (`<p class="verse">`, `<blockquote
                // style="font-style:italic">`) — apply it to the whole block by
                // opening it on the freshly-cleared stack. It lasts until the next
                // block boundary clears it, so a nested styled block resets it;
                // the flat, common case is what this covers.
                if !closing {
                    let style = self.css.for_element(name, attrs);
                    if style != InlineStyle::PLAIN {
                        self.styles.open(style);
                    }
                }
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
            // An inline (or unknown) element: each open pushes an element slot
            // carrying its emphasis — semantic (`<em>`) unioned with any CSS
            // class/inline emphasis — and each close pops one. A void element
            // (`<img>`) opens nothing. Tracking every element (not just the
            // emphasised ones) keeps nesting like `<i><span>…</span>…</i>`
            // balanced.
            Structure::NotStructural => {
                if !closing {
                    self.note_image(name, attrs, out);
                }
                if inline::is_void(name) {
                    return;
                }
                if closing {
                    self.styles.close();
                } else if !self_closing {
                    let style = inline::style_of(name)
                        .unwrap_or(InlineStyle::PLAIN)
                        .with(self.css.for_element(name, attrs));
                    self.styles.open(style);
                }
            }
        }
    }

    fn push_text(&mut self, text: &str, out: &mut Vec<u8>) {
        for ch in text.chars() {
            self.push_char(ch, out);
        }
    }

    /// Record an `<img src=…>` (or SVG `<image xlink:href=…>`) seen in the
    /// markup. A **mid-paragraph** image (visible text already emitted in this
    /// block) flows *inline* — an invisible sentinel is woven into the text and
    /// the prose reads continuously around it. An image **between blocks** (no
    /// text yet) stays a block-level *figure* with its own record, ending the
    /// current block as before.
    fn note_image(&mut self, name: &str, attrs: &str, out: &mut Vec<u8>) {
        let href = if name.eq_ignore_ascii_case("img") {
            super::attr(attrs, "src")
        } else if name.eq_ignore_ascii_case("image") {
            super::attr(attrs, "xlink:href").or_else(|| super::attr(attrs, "href"))
        } else {
            None
        };
        let Some(href) = href else {
            return;
        };
        if href.is_empty() {
            return; // dropping the image is the graceful failure
        }
        // A `data:` URI can never resolve against the archive, and its href
        // *is* the base64 payload — an owned copy of one was a multi-KB
        // *infallible* allocation at the decode trough (the 4380-byte panic
        // that froze the device mid-book, #53's idle variant). Over-long
        // path hrefs go with it: every owned href below the cap is a small
        // allocation the trough's shredded free list always has a hole for.
        // Dropping is survival, not support — rendering base64-embedded
        // images (streamed, never held as an owned payload) is issue #55.
        if href.len() > MAX_HREF
            || href
                .get(..5)
                .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
        {
            return;
        }
        if self.cur.started {
            self.note_inline_image(href, out);
        } else {
            self.note_figure_image(href, out);
        }
    }

    /// A block-level figure: end the current block and remember the image's
    /// place in the record stream for the builder to splice a `KIND_IMAGE`
    /// record into.
    fn note_figure_image(&mut self, href: &str, out: &mut Vec<u8>) {
        if self.images.try_reserve(1).is_err() {
            return; // dropping the image is the graceful failure
        }
        let href: String = href.into();
        self.flush_block(out);
        self.images.push(PendingImage {
            at: out.len(),
            href,
            inline: false,
        });
    }

    /// An inline image: weave an invisible [`OBJECT_REPLACEMENT`] sentinel into
    /// the block text at the image's position and record its href, so the prose
    /// flows continuously and the builder can splice the resolved image into the
    /// paragraph's inline table. The block is *not* ended.
    fn note_inline_image(&mut self, href: &str, out: &mut Vec<u8>) {
        // The sentinel stands in for a visible char, so flush any pending
        // space/break first (in its own emphasis) — word-spacing around the
        // image must survive, exactly as `push_char` does before a real glyph.
        self.flush_pending_separator(out);
        // One record holds at most `MAX_INLINE_IMAGES`; on overflow emit the
        // head as a `continues` record so the extra image lands in the next
        // record's table rather than being dropped (unlike a run overflow).
        if self.cur.inline.len() >= MAX_INLINE_IMAGES {
            self.emit_continuation(out);
        }
        if self.cur.inline.try_reserve(1).is_err() {
            return; // dropping the image is the graceful failure
        }
        let at = self.cur.text.len() as u32;
        self.cur.inline.push((at, href.into()));
        // Append the invisible anchor. `append` may `split` at the size cap; the
        // entry just pushed is rebased alongside `marks` by `split`.
        self.append(OBJECT_REPLACEMENT, self.styles.current(), out);
        self.cur.started = true;
    }

    /// Emit the accumulated text as a `continues` record and continue the same
    /// block with an empty buffer — used when the inline-image table for one
    /// record is full. The current inline emphasis is re-established by the next
    /// appended char's [`record_mark`](Self::record_mark).
    fn emit_continuation(&mut self, out: &mut Vec<u8>) {
        if self.cur.text.is_empty() {
            return;
        }
        self.emit_current(true, out);
        self.cur.text.clear();
        self.cur.marks.clear();
        self.cur.inline.clear();
        self.cur.started = false;
    }

    /// Accumulate `<style>` text for CSS parsing, bounded: past [`MAX_STYLE_TEXT`]
    /// the tail is dropped (a book with a megabyte of inline CSS still decodes;
    /// it just parses the first chunk). A reservation failure surfaces as OOM.
    fn collect_style(&mut self, text: &str) {
        if self.style_buf.len() >= MAX_STYLE_TEXT {
            return;
        }
        if let Err(e) = self.style_buf.try_reserve(text.len()) {
            self.error = Some(e);
            return;
        }
        self.style_buf.push_str(text);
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
        self.flush_pending_separator(out);
        self.append(ch, self.styles.current(), out);
        self.cur.started = true;
    }

    /// Emit any pending collapsed space or `<br>` break (in the emphasis in
    /// force when it was seen) before the next visible char or inline-image
    /// sentinel — but never as a leading separator (nothing visible yet).
    fn flush_pending_separator(&mut self, out: &mut Vec<u8>) {
        if self.cur.started {
            if self.cur.newline {
                self.append('\n', self.cur.pending_style, out);
            } else if self.cur.space {
                self.append(' ', self.cur.pending_style, out);
            }
        }
        self.cur.space = false;
        self.cur.newline = false;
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
                crate::book::inflate::mark_sized(31, want);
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
        // `keep` to zero and leads with the style in force at the seam. Inline
        // images are rebased the same way, so an image never crosses the seam.
        let tail_marks = self.tail_marks(keep);
        let tail_inline = self.partition_tail_inline(cut, keep);
        // A fallible `split_off`: the tail copy is content-sized (up to a
        // whole block), and the infallible version panics under decode-time
        // heap pressure. On OOM the block stays whole and the error surfaces
        // as a decode error (the retry re-decodes the section).
        let mut tail = String::new();
        if let Err(e) = tail.try_reserve_exact(self.cur.text.len().saturating_sub(keep)) {
            crate::book::inflate::mark_sized(32, self.cur.text.len().saturating_sub(keep));
            self.error = Some(e);
            return;
        }
        tail.push_str(self.cur.text.get(keep..).unwrap_or(""));
        self.cur.text.truncate(cut);
        self.cur.marks.retain(|&(at, _)| (at as usize) < cut);
        self.emit_current(true, out);
        self.cur.text = tail;
        self.cur.marks = tail_marks;
        self.cur.inline = tail_inline;
        self.cur.started = !self.cur.text.is_empty();
    }

    /// Split the block's inline images around a [`split`](Self::split) seam:
    /// retain the head's images (anchored before `cut`) in `cur.inline` and
    /// return the tail's (anchored at or after `keep`), each re-based to the
    /// tail's start. An image in the dropped `cut..keep` whitespace seam cannot
    /// occur — a sentinel is never whitespace — but is dropped defensively.
    fn partition_tail_inline(&mut self, cut: usize, keep: usize) -> Vec<(u32, String)> {
        let mut head = Vec::new();
        let mut tail = Vec::new();
        // Bounded at `MAX_INLINE_IMAGES` each; on OOM drop the images (graceful:
        // the sentinels stay in the text as invisible zero-width gaps).
        if head.try_reserve(MAX_INLINE_IMAGES).is_err()
            || tail.try_reserve(MAX_INLINE_IMAGES).is_err()
        {
            self.cur.inline.clear();
            return Vec::new();
        }
        for (off, href) in core::mem::take(&mut self.cur.inline) {
            let o = off as usize;
            if o < cut {
                head.push((off, href));
            } else if o >= keep {
                tail.push((off - keep as u32, href));
            }
        }
        self.cur.inline = head;
        tail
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
        self.cur.inline.clear();
        self.cur.started = false;
        self.cur.space = false;
        self.cur.newline = false;
    }

    fn emit_current(&mut self, continues: bool, out: &mut Vec<u8>) {
        // Placeholder inline entries — dimensions resolved later by the cache
        // builder, which patches each slot in place once its image decodes.
        // `cur.inline` is bounded at `MAX_INLINE_IMAGES`, the Vec's capacity.
        let mut inline: heapless::Vec<InlineImage, MAX_INLINE_IMAGES> = heapless::Vec::new();
        for &(at, _) in &self.cur.inline {
            let _ = inline.push(InlineImage {
                at,
                image: ImageRef {
                    id: 0,
                    width: 0,
                    height: 0,
                },
            });
        }
        let res = match self.cur.kind {
            BlockKind::Paragraph => structured::write_paragraph(
                out,
                &self.cur.text,
                &self.cur.marks,
                &inline,
                continues,
            ),
            BlockKind::Heading(level) => structured::write_heading(
                out,
                level,
                &self.cur.text,
                &self.cur.marks,
                &inline,
                continues,
            ),
        };
        if let Err(e) = res {
            crate::book::inflate::mark(33);
            self.error = Some(e);
            return;
        }
        // Record a pending inline image at each placeholder slot's id-field, so
        // the builder patches resolved dimensions in place once decoded. The
        // record was just appended, so `out.len()` is exactly its end.
        let count = self.cur.inline.len();
        for (index, (_, href)) in self.cur.inline.iter().enumerate() {
            if self.images.try_reserve(1).is_err() {
                return; // losing a later patch is the graceful failure
            }
            let at = structured::inline_id_field_offset(out.len(), count, index);
            self.images.push(PendingImage {
                at,
                href: href.clone(),
                inline: true,
            });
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
/// with a never-closing `<` or `&`. (An image-capped carry is different — it
/// holds a full input chunk by design — so the overflow dump below skips it.)
const MAX_CARRY: usize = 8192;

/// Longest image href kept (an archive path, in practice well under 200
/// bytes). The bound is what keeps every owned href copy in the pipeline —
/// the emitter's pending-image list, the builder's figure/inline splits and
/// probe queue — a small allocation the decode trough's fragmented free list
/// always serves (its recorded failures start at ~896 contiguous bytes).
const MAX_HREF: usize = 512;

/// Bytes moved into the carry per attempt while completing a seam-spanning
/// token (see [`BlockEmitter::push`]): small enough that the reserve finds a
/// hole in a fragmented heap, large enough that a typical split tag or
/// entity completes in one step.
const SEAM_STEP: usize = 1024;

/// Most images collected per [`BlockEmitter::push`]. Each *new* pending image
/// costs the cache builder real storage work (a cache-dir probe is ~150 ms on
/// the device), so bounding the intake bounds the background step — the rest
/// of the chunk waits in the carry. One per push keeps the worst step around
/// half a second even in figure-dense sections.
const MAX_IMAGES_PER_PUSH: usize = 1;

/// Whether a lexed tag is an image reference the emitter would collect.
fn is_image_tag(tag: &RawTag<'_>) -> bool {
    let RawTag::Element {
        name,
        attrs,
        closing: false,
        ..
    } = tag
    else {
        return false;
    };
    if name.eq_ignore_ascii_case("img") {
        super::attr(attrs, "src").is_some_and(|href| !href.is_empty())
    } else if name.eq_ignore_ascii_case("image") {
        super::attr(attrs, "xlink:href")
            .or_else(|| super::attr(attrs, "href"))
            .is_some_and(|href| !href.is_empty())
    } else {
        false
    }
}

/// Bytes in the widest UTF-8 char, the headroom [`BlockEmitter::append`] keeps
/// past the block cap so one more push never reallocates.
const MAX_CHAR: usize = 4;

/// Cap on in-document `<style>` text buffered for CSS parsing — a bound against a
/// pathologically large inline stylesheet. Ample for any real book's `<style>`.
const MAX_STYLE_TEXT: usize = 64 * 1024;

/// Deepest skip nesting tracked: `<head>` plus one nested `<style>`/`<script>`
/// is depth 2; a little headroom past that. A push beyond this is dropped, which
/// only means a pathologically deep nested skip's text isn't dropped/captured —
/// never a crash.
const MAX_SKIP_DEPTH: usize = 4;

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
    /// Inline images anchored in this block: `(byte offset of the sentinel in
    /// `text`, raw href)`, ascending. Bounded at [`MAX_INLINE_IMAGES`]; an
    /// overflow forces a `continues` split so the extra image lands in the next
    /// record rather than being dropped. Rebased alongside `marks` at a split.
    inline: Vec<(u32, String)>,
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
            inline: Vec::new(),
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
    fn an_ampersand_with_a_multibyte_char_in_the_scan_window_does_not_panic() {
        // A `&` with a multi-byte char straddling the entity scanner's ~12-byte
        // `;`-search window used to slice mid-char and panic — hit on a real EPUB
        // with XML-in-prose (`&gt;` near a `…`). A non-entity `&` decodes literal;
        // a valid entity that far from the multi-byte char still decodes.
        assert_eq!(
            blocks("<p>&aaaaaaaaa\u{2026}z</p>"),
            std::vec![blk("p", "&aaaaaaaaa\u{2026}z")]
        );
        assert_eq!(
            blocks("<p>&gt;      \u{2026}z</p>"),
            std::vec![blk("p", "> \u{2026}z")]
        );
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

    /// Decode `input` into styled runs with a book-wide stylesheet `css` in force,
    /// so the CSS class / element / inline-style emphasis path is exercised.
    fn styled_css(css: &str, input: &str) -> Vec<Vec<(String, crate::doc::InlineStyle)>> {
        let mut emphasis = super::super::css::Emphasis::default();
        emphasis.parse_into_bytes(&mut css.as_bytes().to_vec());
        let mut emitter = BlockEmitter::with_css(emphasis);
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

    #[test]
    fn a_css_class_makes_its_span_italic() {
        use crate::doc::InlineStyle;
        assert_eq!(
            styled_css(
                ".i { font-style: italic }",
                "<p>plain <span class=\"i\">slanted</span> plain</p>"
            ),
            std::vec![std::vec![
                run("plain ", InlineStyle::PLAIN),
                run("slanted", InlineStyle::ITALIC),
                run(" plain", InlineStyle::PLAIN),
            ]]
        );
    }

    #[test]
    fn a_css_class_can_make_a_span_bold() {
        use crate::doc::InlineStyle;
        assert_eq!(
            styled_css(
                ".strong { font-weight: bold }",
                "<p><span class=\"strong\">heavy</span></p>"
            ),
            std::vec![std::vec![run("heavy", InlineStyle::BOLD)]]
        );
    }

    #[test]
    fn an_inline_style_attribute_styles_its_element() {
        use crate::doc::InlineStyle;
        assert_eq!(
            styled_css("", "<p>a <span style=\"font-style:italic\">b</span> c</p>"),
            std::vec![std::vec![
                run("a ", InlineStyle::PLAIN),
                run("b", InlineStyle::ITALIC),
                run(" c", InlineStyle::PLAIN),
            ]]
        );
    }

    #[test]
    fn css_class_and_semantic_tag_emphasis_combine() {
        use crate::doc::InlineStyle;
        // `<b>` (semantic bold) around a CSS-italic class → bold-italic run.
        assert_eq!(
            styled_css(
                ".i { font-style: italic }",
                "<p><b><span class=\"i\">x</span></b></p>"
            ),
            std::vec![std::vec![run(
                "x",
                InlineStyle::BOLD.with(InlineStyle::ITALIC)
            )]]
        );
    }

    #[test]
    fn a_plain_span_nested_in_a_styled_span_keeps_the_outer_emphasis() {
        use crate::doc::InlineStyle;
        // The inner plain `</span>` must not end the outer italic early: both the
        // inner word and the trailing text stay italic.
        assert_eq!(
            styled_css(
                ".i { font-style: italic }",
                "<p><span class=\"i\">out <span>in</span> tail</span></p>"
            ),
            std::vec![std::vec![run("out in tail", InlineStyle::ITALIC)]]
        );
    }

    #[test]
    fn an_in_document_style_block_supplies_class_emphasis() {
        use crate::doc::InlineStyle;
        // The `<style>` in the head defines the class the body uses; its text is
        // captured (not rendered) and applied to the run.
        let html = "<html><head><style>.em { font-style: italic }</style></head>\
            <body><p>see <span class=\"em\">this</span></p></body></html>";
        assert_eq!(
            styled_css("", html),
            std::vec![std::vec![
                run("see ", InlineStyle::PLAIN),
                run("this", InlineStyle::ITALIC),
            ]]
        );
    }

    #[test]
    fn a_mid_paragraph_img_flows_inline_and_keeps_emphasis() {
        use crate::doc::{InlineStyle, OBJECT_REPLACEMENT};
        // A mid-paragraph `<img>` opens no span and no longer ends the block —
        // it flows inline, an invisible sentinel woven into the text at its
        // position. The paragraph stays one block and the surrounding italic
        // holds across the image (one coalesced italic run through the sentinel).
        let text = std::format!("before{OBJECT_REPLACEMENT}after");
        assert_eq!(
            styled_css(
                ".i { font-style: italic }",
                "<p><span class=\"i\">before<img src=\"x.png\">after</span></p>"
            ),
            std::vec![std::vec![run(&text, InlineStyle::ITALIC)]]
        );
    }

    #[test]
    fn img_and_svg_image_tags_are_collected_with_their_position() {
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        emitter.push("<p>before</p><img src=\"pics/a.jpg\"/>", &mut out);
        emitter.push(
            "<svg><image xlink:href=\"b.png\" width=\"5\"/></svg><p>after</p>",
            &mut out,
        );
        emitter.finish(&mut out);
        let images = emitter.take_images();
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].href, "pics/a.jpg");
        assert_eq!(images[1].href, "b.png");
        // Both offsets fall between the records around them: after "before",
        // before "after" — and in order.
        assert!(images[0].at <= images[1].at);
        assert!(images[1].at < out.len());
        // Draining twice yields nothing new.
        assert!(emitter.take_images().is_empty());
    }

    /// Emit `input` in one chunk and return `(decoded blocks, all pending
    /// images)`, draining the per-push image cap via `resume` so every image is
    /// collected regardless of how the cap paces them.
    fn blocks_and_images(input: &str) -> (Vec<Blk>, Vec<PendingImage>) {
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        emitter.push(input, &mut out);
        let mut images = emitter.take_images();
        let mut guard = 0;
        while emitter.backlog() {
            emitter.resume(&mut out);
            images.extend(emitter.take_images());
            guard += 1;
            assert!(guard < 1000, "resume loop did not terminate");
        }
        emitter.finish(&mut out);
        images.extend(emitter.take_images());
        assert!(!emitter.out_of_memory(), "emitter must not OOM in tests");
        (decode(&out), images)
    }

    /// A figure-dense chunk several KB past the image cap — the shape whose
    /// post-cap remainder used to park as one content-sized block
    /// (`fail_site=30:7168` on device).
    fn figure_dense() -> String {
        let mut input = String::new();
        for i in 0..30 {
            input.push_str(&std::format!(
                "<p>lorem ipsum dolor sit amet {i} <img src=\"t{i}.png\"/> \
                 consectetur <b>adipiscing</b> elit sed do eiusmod tempor \
                 incididunt ut labore et dolore magna aliqua {i}</p>"
            ));
        }
        input
    }

    #[test]
    fn a_capped_push_parks_its_remainder_in_seam_sized_segments() {
        let input = figure_dense();
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        emitter.push(&input, &mut out);
        assert!(emitter.backlog(), "the second image must cap the push");
        // The load-bearing property: no parked allocation is content-sized.
        assert!(
            emitter.parked.len() >= 2,
            "a multi-KB remainder must split into several segments"
        );
        assert!(
            emitter.parked.iter().all(|s| s.len() <= SEAM_STEP),
            "every parked segment must fit a small heap hole"
        );
    }

    #[test]
    fn a_segmented_backlog_drains_to_the_same_blocks_as_char_sized_pushes() {
        // Differential: the same markup fed as one capped push (segmented
        // park + resume drain) and as one-char pushes (the seam machinery)
        // must produce identical blocks and images — segment boundaries land
        // at arbitrary offsets, so any token-reassembly bug shows here.
        let input = figure_dense();
        let (via_park, images_park) = blocks_and_images(&input);

        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        let mut images = Vec::new();
        for i in (0..input.len()).filter(|i| input.is_char_boundary(*i)) {
            let piece = input.get(i..).and_then(|r| r.char_indices().next());
            let Some((_, ch)) = piece else { break };
            let mut buf = [0u8; 4];
            emitter.push(ch.encode_utf8(&mut buf), &mut out);
            images.extend(emitter.take_images());
            let mut guard = 0;
            while emitter.backlog() {
                emitter.resume(&mut out);
                images.extend(emitter.take_images());
                guard += 1;
                assert!(guard < 1000, "resume loop did not terminate");
            }
        }
        emitter.finish(&mut out);
        images.extend(emitter.take_images());
        assert!(!emitter.out_of_memory());
        assert_eq!(via_park, decode(&out));
        let hrefs = |v: &[PendingImage]| v.iter().map(|i| i.href.clone()).collect::<Vec<String>>();
        assert_eq!(hrefs(&images_park), hrefs(&images));
    }

    #[test]
    fn finish_drains_a_capped_backlog_completely() {
        // A section ending while capped (text done, backlog parked): `finish`
        // must consume every parked segment — blocks and images both — with
        // the cap disabled, and must not spin on the undrained image list.
        let input = figure_dense();
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        emitter.push(&input, &mut out);
        assert!(emitter.backlog());
        emitter.finish(&mut out);
        assert!(!emitter.out_of_memory());
        let images = emitter.take_images();
        assert_eq!(images.len(), 30, "every figure survives the final drain");
        assert_eq!(decode(&out).len(), 30, "every paragraph survives");
    }

    #[test]
    fn a_mid_paragraph_image_flows_inline_in_one_block() {
        // The `<img>` sits between visible text, so it flows inline: one
        // paragraph with an invisible sentinel where the image goes, and the
        // pending image is marked inline (a slot to patch, not a figure record).
        let (blocks, images) = blocks_and_images("<p>a<img src=\"x.png\">b</p>");
        assert_eq!(blocks, std::vec![blk("p", "a\u{FFFC}b")]);
        assert_eq!(images.len(), 1);
        assert!(images[0].inline, "a mid-paragraph image is inline");
        assert_eq!(images[0].href, "x.png");
    }

    #[test]
    fn an_image_between_paragraphs_is_a_figure() {
        // No visible text is open when the `<img>` arrives, so it is a
        // block-level figure: the two paragraphs stay separate and carry no
        // sentinel, and the image is not inline.
        let (blocks, images) = blocks_and_images("<p>a</p><img src=\"x.png\"><p>b</p>");
        assert_eq!(blocks, std::vec![blk("p", "a"), blk("p", "b")]);
        assert_eq!(images.len(), 1);
        assert!(!images[0].inline, "a between-blocks image is a figure");
    }

    #[test]
    fn an_image_at_paragraph_start_is_a_figure() {
        // Leading image, no text emitted yet: a figure, and the following text
        // is a plain paragraph with no sentinel.
        let (blocks, images) = blocks_and_images("<p><img src=\"x.png\">text</p>");
        assert_eq!(blocks, std::vec![blk("p", "text")]);
        assert_eq!(images.len(), 1);
        assert!(!images[0].inline);
    }

    #[test]
    fn a_heading_flows_an_inline_image() {
        let (blocks, images) = blocks_and_images("<h2>Ch<img src=\"x.png\">apter</h2>");
        assert_eq!(blocks, std::vec![blk("h2", "Ch\u{FFFC}apter")]);
        assert_eq!(images.len(), 1);
        assert!(images[0].inline);
    }

    #[test]
    fn a_space_before_an_inline_image_survives_as_a_word_break() {
        // "a <img>b" keeps the space before the image (word-spacing must not be
        // swallowed by the sentinel), and none after (the source has none).
        let (blocks, images) = blocks_and_images("<p>a <img src=\"x.png\">b</p>");
        assert_eq!(blocks, std::vec![blk("p", "a \u{FFFC}b")]);
        assert!(images[0].inline);
    }

    #[test]
    fn too_many_inline_images_split_records_without_dropping_any() {
        // More inline images than one record holds: the block splits into
        // `continues` records so the overflow lands in the next table — every
        // image is preserved (unlike a run-style overflow, which merges).
        let n = MAX_INLINE_IMAGES + 3;
        let mut html = std::string::String::from("<p>");
        for i in 0..n {
            html.push_str(&std::format!("w{i}<img src=\"{i}.png\">"));
        }
        html.push_str("z</p>");
        let (blocks, images) = blocks_and_images(&html);
        let inline_count = images.iter().filter(|i| i.inline).count();
        assert_eq!(inline_count, n, "no inline image dropped on overflow");
        assert!(
            blocks.len() > 1,
            "overflow splits the paragraph into continues records"
        );
        assert!(blocks.iter().all(|b| b.kind == "p"));
    }

    #[test]
    fn a_figure_dense_chunk_caps_images_per_push_and_resumes_from_the_carry() {
        // Five images in one chunk: the push collects at most the cap, parks
        // the rest, and `resume` picks them up — with no text lost or
        // reordered across the seam.
        let html = "<p>a</p><img src=\"1.png\"/><img src=\"2.png\"/>\
                    <img src=\"3.png\"/><img src=\"4.png\"/><img src=\"5.png\"/><p>z</p>";
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        emitter.push(html, &mut out);
        let first = emitter.take_images();
        assert_eq!(first.len(), MAX_IMAGES_PER_PUSH, "capped per push");
        assert!(emitter.backlog(), "the rest is parked in the carry");

        let mut hrefs: Vec<String> = first.into_iter().map(|i| i.href).collect();
        let mut guard = 0;
        while emitter.backlog() {
            emitter.resume(&mut out);
            hrefs.extend(emitter.take_images().into_iter().map(|i| i.href));
            guard += 1;
            assert!(guard < 10, "resume must make progress");
        }
        emitter.finish(&mut out);
        hrefs.extend(emitter.take_images().into_iter().map(|i| i.href));
        assert_eq!(
            hrefs,
            std::vec!["1.png", "2.png", "3.png", "4.png", "5.png"],
            "all images collected, in document order"
        );
        assert_eq!(
            decode(&out),
            std::vec![blk("p", "a"), blk("p", "z")],
            "text around the capped run is intact"
        );
    }

    #[test]
    fn an_img_without_src_or_inside_head_is_ignored() {
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        emitter.push(
            "<head><img src=\"chrome.png\"></head><p>x<img></p>",
            &mut out,
        );
        emitter.finish(&mut out);
        assert!(
            emitter.take_images().is_empty(),
            "no src, or inside a skipped element: not collected"
        );
    }

    #[test]
    fn an_unstyled_class_leaves_text_plain() {
        use crate::doc::InlineStyle;
        assert_eq!(
            styled_css(
                ".i { font-style: italic }",
                "<p><span class=\"other\">x</span></p>"
            ),
            std::vec![std::vec![run("x", InlineStyle::PLAIN)]]
        );
    }

    #[test]
    fn a_styled_block_element_emphasises_its_whole_text() {
        use crate::doc::InlineStyle;
        // A class on the block itself (`<p class="verse">`) — a common way to set
        // a whole paragraph italic — must italicise the entire paragraph.
        assert_eq!(
            styled_css(
                ".verse { font-style: italic }",
                "<p class=\"verse\">a line of verse</p>"
            ),
            std::vec![std::vec![run("a line of verse", InlineStyle::ITALIC)]]
        );
        // And via an inline style on a block.
        assert_eq!(
            styled_css(
                "",
                "<blockquote style=\"font-weight:bold\">quoted</blockquote>"
            ),
            std::vec![std::vec![run("quoted", InlineStyle::BOLD)]]
        );
    }

    #[test]
    fn a_styled_block_does_not_bleed_into_the_next_block() {
        use crate::doc::InlineStyle;
        assert_eq!(
            styled_css(
                ".i { font-style: italic }",
                "<p class=\"i\">slanted</p><p>upright</p>"
            ),
            std::vec![
                std::vec![run("slanted", InlineStyle::ITALIC)],
                std::vec![run("upright", InlineStyle::PLAIN)],
            ]
        );
    }

    #[test]
    fn an_unquoted_url_ending_in_slash_does_not_break_emphasis_balance() {
        use crate::doc::InlineStyle;
        // `<a href=http://x/>` (unquoted, trailing slash) must NOT be read as a
        // self-closing tag: its `</a>` closes the `<a>` slot, not the outer
        // italic, so the text after the link stays italic.
        assert_eq!(
            styled_css(
                "",
                "<p><em>before <a href=http://x/>link</a> after</em></p>"
            ),
            std::vec![std::vec![run("before link after", InlineStyle::ITALIC)]]
        );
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
