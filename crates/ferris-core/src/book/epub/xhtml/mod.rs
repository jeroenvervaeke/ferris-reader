//! XHTML → structured blocks: turn EPUB content documents into the block
//! records the reader pages (see [`crate::doc::structured`]).
//!
//! This is deliberately *not* a DOM or an XML parser — the reader needs readable
//! prose with the little structure it renders, so this is a single streaming
//! pass that keeps text, turns block-level elements into [`Block`] boundaries
//! (paragraphs, headings, nested quotes, a rule for `<hr>`), turns inline emphasis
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
//! Outside `<pre>`, whitespace is normalised the way a browser collapses it:
//! any run of source whitespace becomes a single space, structure comes only
//! from block-element boundaries, and a `<br>` is a hard line break kept inside
//! the block's text. `<pre>` retains spaces and line breaks, expanding tabs to
//! four spaces. The tag/entity lexing lives in [`tokenize`].

mod datauri;
mod inline;
mod structure;
mod table;
mod tokenize;

// The OPF metadata parser in [`super`] decodes entities in title/author text
// with the same rules as prose.
pub(super) use tokenize::entity_span;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::doc::structured::{self, MAX_BLOCK_TEXT};
use crate::doc::{
    ImageId, ImageRef, InlineImage, InlineStyle, ListMarker, StyleMark, MAX_INLINE_IMAGES,
    OBJECT_REPLACEMENT,
};
pub use datauri::DATA_HREF_PREFIX;
use datauri::{Probe, Pump};
#[cfg(test)]
use datauri::{DATA_BUF, MAX_DATA_IMAGE_BYTES};
use inline::StyleStack;
use structure::{BlockKind, SkipKind, Structure};
use tokenize::{tag_span, RawTag, TagKind};

use super::css::{Emphasis, SharedEmphasis};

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
    /// The immutable book-wide CSS emphasis map. Sharing it avoids cloning its
    /// owned rule names at every section boundary.
    css: Option<SharedEmphasis>,
    /// Rules from this section's own `<style>` blocks.
    local_css: Emphasis,
    /// Accumulates the text of the `<style>` element currently open, parsed into
    /// [`local_css`](Self::local_css) at its close.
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
    /// The outer HTML table currently being decoded. Table parsing owns its
    /// bounded row/cell state in the dedicated module; ordinary prose state
    /// stays dormant until the matching `</table>`.
    table: Option<Box<table::Table>>,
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
    error: bool,
    /// Fragment ids requested by the on-demand TOC loader. Normal book decode
    /// leaves this empty. A hit records the ordinal of the next ordinary block
    /// record; the reader resolves that ordinal against the finished cache,
    /// where image/table records can differ without shifting the target.
    /// Fragment targets followed by open list states. They never overlap in
    /// shape: anchors are a fixed prefix, lists a push/pop suffix.
    tracked: Vec<Tracked>,
    records: u32,
    /// Bit 0 = anchor-only pass; upper bits = untracked list nesting.
    mode: u8,
    /// Open `<blockquote>` nesting. Wider than the cache byte so malformed
    /// markup can saturate each emitted depth without losing close-tag balance.
    quote_depth: u16,
    /// Open `<pre>` nesting. Text is emitted byte-faithfully while non-zero.
    pre_depth: u16,
    /// A retained CR in preformatted text, used to normalize CRLF to one newline.
    pre_cr: bool,
    /// Streaming `data:` payload state and bounded decoded-byte handoff.
    data: datauri::Stream,
}

struct TrackedAnchor {
    hash: u32,
    record: Option<u32>,
    pending: bool,
}

enum Tracked {
    Anchor(TrackedAnchor),
    List(ListState),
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
    pub at: u32,
    /// Start of the record containing `at`. Bytes before this boundary can be
    /// flushed without exposing an unresolved image slot.
    pub record_at: u32,
    /// The tag's `src` / `xlink:href`, exactly as written (resolved later
    /// against the section's directory).
    pub href: String,
    /// Bounded decoded `alt` text, empty when the tag has none.
    pub alt: String,
}

impl PendingImage {
    #[must_use]
    pub fn is_inline(&self) -> bool {
        self.at != self.record_at
    }
}

impl BlockEmitter {
    /// A decoder with no CSS emphasis map — semantic emphasis tags only. Used by
    /// the tests and any caller without a stylesheet.
    #[must_use]
    pub fn new() -> Self {
        Self::with_css(None)
    }

    /// A decoder that resolves class/inline emphasis through `css` (the book's
    /// stylesheet map), on top of the semantic emphasis tags.
    #[must_use]
    pub fn with_css(css: Option<SharedEmphasis>) -> Self {
        Self {
            skip: heapless::Vec::new(),
            styles: StyleStack::default(),
            css,
            local_css: Emphasis::default(),
            style_buf: String::new(),
            carry: String::new(),
            parked: alloc::collections::VecDeque::new(),
            cur: CurBlock::new(BlockKind::Paragraph),
            table: None,
            images: Vec::new(),
            capped: false,
            finishing: false,
            error: false,
            tracked: Vec::new(),
            records: 0,
            mode: 0,
            quote_depth: 0,
            pre_depth: 0,
            pre_cr: false,
            data: datauri::Stream::default(),
        }
    }

    pub(super) fn with_anchor_hashes(
        css: Option<SharedEmphasis>,
        hashes: impl Iterator<Item = u32>,
    ) -> Self {
        let mut emitter = Self::with_css(css);
        emitter.mode |= 1;
        for hash in hashes {
            if emitter
                .tracked
                .iter()
                .any(|tracked| matches!(tracked, Tracked::Anchor(anchor) if anchor.hash == hash))
            {
                continue;
            }
            if emitter.tracked.try_reserve(1).is_err() {
                emitter.error = true;
                break;
            }
            emitter.tracked.push(Tracked::Anchor(TrackedAnchor {
                hash,
                record: None,
                pending: false,
            }));
        }
        emitter
    }

    pub(super) fn anchor_record(&self, hash: u32) -> Option<u32> {
        self.tracked.iter().find_map(|tracked| match tracked {
            Tracked::Anchor(anchor) if anchor.hash == hash => anchor.record,
            _ => None,
        })
    }

    /// Whether the last push stopped at the per-push image cap with
    /// unconsumed markup parked. The driver must call
    /// [`resume`](Self::resume) (after draining [`take_images`]) instead of
    /// pushing new input, or the backlog would grow past its bound.
    ///
    /// [`take_images`]: Self::take_images
    #[cfg(test)]
    #[must_use]
    pub fn backlog(&self) -> bool {
        self.capped || !self.parked.is_empty()
    }

    #[must_use]
    pub fn has_parked(&self) -> bool {
        !self.parked.is_empty()
    }

    /// Continue consuming the parked backlog (no new input), collecting up to
    /// the image cap again.
    pub fn resume(&mut self, out: &mut Vec<u8>) {
        loop {
            let Some(seg) = self.parked.pop_front() else {
                // No parked segments: the token-seam carry still gets its
                // own chance to make progress (the pre-segmentation path).
                self.push_inner("", out, true);
                return;
            };
            let before = self.parked.len();
            self.push_inner(&seg, out, true);
            // A capped stop inside the segment parked its remainder at the
            // back; rotate it to the front — it precedes the still-queued
            // segments in document order.
            let added = self.parked.len().saturating_sub(before);
            if added > 0 {
                self.parked.rotate_right(added);
            }
            if self.capped || self.error {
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

    /// Swap pending images into a caller-owned reusable batch. The caller
    /// returns its emptied capacity to the emitter for the next parse slice.
    pub fn swap_images(&mut self, batch: &mut Vec<PendingImage>) {
        batch.clear();
        core::mem::swap(&mut self.images, batch);
    }

    /// Queue an image selected directly by a manifest fallback as a standalone
    /// figure, without manufacturing XHTML around an arbitrary archive path.
    pub(super) fn push_figure(&mut self, href: String, out: &mut Vec<u8>) {
        if !href.is_empty() && href.len() <= MAX_HREF {
            self.note_figure_image(href, String::new(), out);
        }
    }

    /// Feed one chunk of XHTML, appending any completed block records to `out`. A
    /// tag or entity cut by the chunk boundary is buffered until the next `push`.
    #[cfg(test)]
    pub fn push(&mut self, chunk: &str, out: &mut Vec<u8>) {
        crate::profile_scope!("xhtml.push");
        // A capped emitter must not consume new input ahead of the parked
        // backlog (older in document order) — park the chunk behind it. The
        // driver drains between pumps, but one reader pump can split into two
        // pushes at a UTF-8 chunk seam, so the second push can arrive while
        // the first's cap still stands.
        if self.capped || !self.parked.is_empty() {
            self.park(chunk);
            return;
        }
        self.push_inner(chunk, out, true);
    }

    /// Feed input whose backing buffer remains alive until the next call.
    /// Returns the consumed byte prefix, leaving an image-capped suffix in the
    /// caller's buffer instead of copying it into [`parked`](Self::parked).
    pub fn push_borrowed(&mut self, chunk: &str, out: &mut Vec<u8>) -> usize {
        if !self.parked.is_empty() {
            return 0;
        }
        self.push_inner(chunk, out, false)
    }

    /// [`push`](Self::push) without the backlog guard — the internal entry
    /// [`resume`](Self::resume) and [`finish`](Self::finish) use to consume
    /// parked segments themselves.
    fn push_inner(&mut self, chunk: &str, out: &mut Vec<u8>, park_capped: bool) -> usize {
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
            if self.carry.try_reserve(piece.len()).is_err() {
                crate::book::inflate::mark_sized(30, piece.len());
                self.error = true;
                return chunk.len().saturating_sub(rest.len());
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
                if park_capped {
                    self.park(rest);
                    rest = "";
                }
            } else {
                // An incomplete token's tail: it must end up contiguous for
                // the lexer, so it goes to the carry whole. Bounded by
                // MAX_CARRY (the stuck-token dump below), not content-sized.
                if self.carry.try_reserve(rest.len()).is_err() {
                    crate::book::inflate::mark_sized(30, rest.len());
                    self.error = true;
                    return chunk.len().saturating_sub(rest.len());
                }
                self.carry.push_str(rest);
                rest = "";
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
        chunk.len().saturating_sub(rest.len())
    }

    /// Flush any buffered input and the final open block at end of document; a
    /// still-incomplete token is treated as complete (best effort on a truncated
    /// document). Returns `false` when the flush stopped at a `data:` image
    /// drain point (a completed payload, or a full data buffer): the
    /// driver drains the bytes and calls `finish` again — re-entrant until it
    /// returns `true`.
    pub fn finish(&mut self, out: &mut Vec<u8>) -> bool {
        // Drain the post-cap backlog first, image cap disabled (`finishing`):
        // the final flush consumes everything, and nobody drains images
        // mid-way. Data-image drain points still stop the flush — their bytes
        // must cross to the builder in bounded hops even at end of document.
        self.finishing = true;
        loop {
            if self.error {
                break;
            }
            self.capped = false;
            if let Some(seg) = self.parked.pop_front() {
                let before = self.parked.len();
                self.push_inner(&seg, out, true);
                // A capped stop inside the segment parked its remainder at
                // the back; rotate it to the front (as `resume` does).
                let added = self.parked.len().saturating_sub(before);
                if added > 0 {
                    self.parked.rotate_right(added);
                }
                if self.capped {
                    return false;
                }
                continue;
            }
            if !self.carry.is_empty() {
                let mut buf = core::mem::take(&mut self.carry);
                let consumed = self.run(&buf, out, true);
                if self.capped {
                    // The unconsumed tail is complete markup (a data payload
                    // mid-stream) — park it for the next `finish` round.
                    buf.drain(..consumed);
                    self.park(&buf);
                    return false;
                }
                continue;
            }
            break;
        }
        // A payload the document truncated mid-stream: drop the image,
        // best-effort like any other truncated token.
        self.data.abort();
        if let Some(mut table) = self.table.take() {
            if table.finish(out).is_err() {
                self.error = true;
            }
        }
        self.flush_block(out);
        true
    }

    /// Decoded `data:` payload bytes awaiting the cache builder — everything
    /// streamed since the last [`clear_data`](Self::clear_data), bounded at
    /// [`DATA_BUF`]. The builder appends them to its spill file (or writes
    /// the completed image's source file) between build steps.
    #[must_use]
    pub fn data_bytes(&self) -> &[u8] {
        self.data.bytes()
    }

    /// The builder consumed [`data_bytes`](Self::data_bytes).
    pub fn clear_data(&mut self) {
        self.data.clear();
    }

    /// Whether the emitter stopped at a `data:` drain point, or holds decoded
    /// payload bytes: the caller must drain the byte channel before feeding
    /// (or final-flushing) any further markup — unlike an ordinary image-cap
    /// backlog, which the end-of-document flush may consume in one go.
    #[must_use]
    pub fn data_backlog(&self) -> bool {
        self.data.backlog()
    }

    /// Whether a data image was dropped *after* handing bytes over (overflow,
    /// malformed payload, allocation refusal): the builder discards its spill.
    /// Cleared by the call.
    pub fn take_data_abandoned(&mut self) -> bool {
        self.data.take_abandoned()
    }

    /// The `(id, decoded length)` of a data image that completed at this
    /// drain stop, if one did — the builder closes the payload's file against
    /// it. Cleared by the call.
    pub fn take_data_completed(&mut self) -> Option<(u32, u64)> {
        self.data.take_completed()
    }

    /// Whether a record append (or a stylesheet parse) ran out of heap during
    /// decoding.
    #[must_use]
    pub fn out_of_memory(&self) -> bool {
        self.error || self.local_css.out_of_memory()
    }

    /// Park post-cap markup for [`resume`](Self::resume), split into
    /// char-boundary segments of at most [`SEAM_STEP`] bytes, each reserved
    /// fallibly. A failure surfaces as the emitter's out-of-memory (already-
    /// parked segments stay queued; the section build aborts and retries).
    fn park(&mut self, mut rest: &str) {
        while !rest.is_empty() {
            if self.parked.try_reserve(1).is_err() {
                crate::book::inflate::mark_sized(30, core::mem::size_of::<String>());
                self.error = true;
                return;
            }
            let mut step = rest.len().min(SEAM_STEP);
            while !rest.is_char_boundary(step) {
                step -= 1;
            }
            let piece = rest.get(..step).unwrap_or("");
            let mut seg = String::new();
            if seg.try_reserve_exact(piece.len()).is_err() {
                crate::book::inflate::mark_sized(30, piece.len());
                self.error = true;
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
            // A `data:` image payload in flight consumes ahead of the lexer.
            if self.data.active() {
                let pumped = self.data.pump(rest);
                let step = pumped.consumed();
                consumed += step;
                rest = rest.get(step..).unwrap_or("");
                match pumped {
                    Pump::Drain(_) => self.capped = true,
                    Pump::Finished {
                        image: Some(mut image),
                        ..
                    } => {
                        let href = core::mem::take(&mut image.href);
                        let placed = if self.anchor_only() {
                            self.note_anchor_image(out);
                            false
                        } else if self.cur.started {
                            self.note_inline_image(href, String::new(), out)
                        } else {
                            self.note_figure_image(href, String::new(), out)
                        };
                        self.data.settle(image, placed);
                        self.capped = placed;
                    }
                    Pump::Finished { image: None, .. } if self.anchor_only() => {
                        self.note_anchor_image(out);
                    }
                    Pump::Pending(_) | Pump::Finished { .. } => {}
                }
                if self.capped || self.error || self.data.active() {
                    // Stopped at a drain point, or the payload continues in
                    // the next chunk — either way this chunk is done.
                    break;
                }
                continue;
            }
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
                // A `data:` image tag switches to payload streaming *before*
                // the tag lexer would try to buffer the whole multi-KB tag
                // into the carry (and past MAX_CARRY, dump it as prose).
                // Inside a skip region the normal lexer handles the tag —
                // its content is dropped anyway.
                if self.skip.is_empty() {
                    match datauri::probe(rest, is_final) {
                        Probe::No => {}
                        Probe::Undecided => break, // wait for more input
                        Probe::Data { skip, kind, quote } => {
                            // Table images are deliberately omitted, but their
                            // payload still needs the streaming eater: handing
                            // a multi-KB data URI to the tag lexer can overflow
                            // its bounded carry and expose base64 as prose.
                            self.data.start(
                                kind,
                                quote,
                                self.anchor_only() || self.table.is_some(),
                            );
                            consumed += skip;
                            rest = rest.get(skip..).unwrap_or("");
                            continue;
                        }
                    }
                }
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
                                Some(ch) => {
                                    let mut encoded = [0; 4];
                                    self.push_text(ch.encode_utf8(&mut encoded), out);
                                }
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
        let (anchor, before) = match &tag {
            RawTag::Element {
                name, attrs, kind, ..
            } if self.skip.is_empty()
                && !kind.is_close()
                && self.table.is_none()
                && !name.eq_ignore_ascii_case("table")
                && !matches!(structure::classify(name, *kind), Structure::Skip(_)) =>
            {
                let id = super::attr(attrs, "id")
                    .or_else(|| super::attr(attrs, "xml:id"))
                    .or_else(|| {
                        name.eq_ignore_ascii_case("a")
                            .then(|| super::attr(attrs, "name"))
                            .flatten()
                    })
                    .filter(|id| !id.is_empty())
                    .map(|id| crate::book::fnv32(id.as_bytes()));
                (
                    id,
                    matches!(structure::classify(name, *kind), Structure::Rule),
                )
            }
            _ => (None, false),
        };
        if before {
            if let Some(hash) = anchor {
                self.register_anchor(hash);
            }
        }
        self.apply_tag_inner(tag, out);
        if !before {
            if let Some(hash) = anchor {
                self.register_anchor(hash);
            }
        }
    }

    fn apply_tag_inner(&mut self, tag: RawTag, out: &mut Vec<u8>) {
        let RawTag::Element { name, attrs, kind } = tag else {
            return; // comment / doctype / PI: nothing
        };
        // Inside a skipped element, only its own close tag and a *nested* skip
        // element (a `<style>`/`<script>` within `<head>`) change anything.
        if let Some(&top) = self.skip.last() {
            if kind.is_close() {
                if name.eq_ignore_ascii_case(top.name()) {
                    // A closing `</style>` hands its captured text to the CSS map.
                    if top == SkipKind::Style {
                        // Taking the buffer (rather than clearing it) also
                        // frees its capacity — in-document styles are rare
                        // enough that holding it would only fragment the heap.
                        let mut sheet = core::mem::take(&mut self.style_buf).into_bytes();
                        self.local_css.parse_into_bytes(&mut sheet);
                    }
                    self.skip.pop();
                }
            } else if kind.is_open() {
                if let Structure::Skip(skip) = structure::classify(name, kind) {
                    let _ = self.skip.push(skip);
                }
            }
            return;
        }
        if let Some(table) = self.table.as_mut() {
            if !kind.is_close() {
                if let Structure::Skip(skip) = structure::classify(name, kind) {
                    if kind.is_open() {
                        let _ = self.skip.push(skip);
                    }
                    return;
                }
            }
            match table.tag(name, attrs, kind, out) {
                Ok(true) => {
                    self.table = None;
                    self.styles.clear();
                    self.cur.kind = self.active_block_kind();
                }
                Ok(false) => {}
                Err(_) => self.error = true,
            }
            return;
        }
        if name.eq_ignore_ascii_case("table") && !kind.is_close() {
            self.flush_block(out);
            self.styles.clear();
            let Some(mut table) = crate::book::try_boxed_with(table::Table::new) else {
                self.error = true;
                return;
            };
            if kind == TagKind::Empty {
                if table.finish(out).is_err() {
                    self.error = true;
                }
            } else {
                self.table = Some(table);
            }
            self.cur.kind = self.active_block_kind();
            return;
        }
        if name.eq_ignore_ascii_case("ul") || name.eq_ignore_ascii_case("ol") {
            self.flush_block(out);
            self.styles.clear();
            if kind.is_close() {
                let closed = if self.take_list_overflow() {
                    false
                } else if matches!(self.tracked.last(), Some(Tracked::List(_))) {
                    self.tracked.pop();
                    true
                } else {
                    false
                };
                if closed && self.list_len() == 0 {
                    if structured::write_list_end(out).is_err() {
                        self.error = true;
                    } else {
                        self.note_record();
                    }
                }
            } else if kind.is_open() {
                let ordered = name.eq_ignore_ascii_case("ol");
                let next = if ordered {
                    super::attr(attrs, "start")
                        .and_then(|value| value.parse::<i32>().ok())
                        .unwrap_or(1)
                } else {
                    0
                };
                if self.list_len() >= MAX_LIST_DEPTH || self.tracked.try_reserve(1).is_err() {
                    // ponytail: deeper/refused list state flattens to the last
                    // retained style; raise the cap only for real books.
                    self.add_list_overflow();
                } else {
                    self.tracked.push(Tracked::List(ListState {
                        ordered,
                        next,
                        item_open: false,
                        marker: None,
                    }));
                }
            }
            self.cur.kind = self.active_block_kind();
            return;
        }
        if name.eq_ignore_ascii_case("li") {
            self.flush_block(out);
            self.styles.clear();
            self.cur.kind = if kind.is_close() {
                if self.list_overflow() == 0 {
                    if let Some(list) = self.last_list_mut() {
                        list.item_open = false;
                        list.marker = None;
                    }
                }
                self.active_block_kind()
            } else {
                let depth = self
                    .list_len()
                    .saturating_add(usize::from(self.list_overflow()))
                    .saturating_sub(1)
                    .min(u8::MAX as usize) as u8;
                let marker = match self.last_list_mut() {
                    Some(list) if list.ordered => {
                        let value = super::attr(attrs, "value")
                            .and_then(|value| value.parse::<i32>().ok())
                            .unwrap_or(list.next);
                        list.next = value.saturating_add(1);
                        ListMarker::Ordinal(value)
                    }
                    _ => ListMarker::Bullet,
                };
                if self.list_overflow() == 0 {
                    if let Some(list) = self.last_list_mut() {
                        list.item_open = true;
                        list.marker = Some(marker);
                    }
                }
                BlockKind::ListItem {
                    marker: Some(marker),
                    depth,
                }
            };
            if !kind.is_close() {
                let style = self.element_style(name, attrs);
                if style != InlineStyle::PLAIN {
                    self.styles.open(style);
                }
            }
            return;
        }
        match structure::classify(name, kind) {
            // A skip element opens a drop/capture region — but a self-closing one
            // (`<script src=… />`) has no content and no close, so it opens nothing.
            Structure::Skip(skip) => {
                if kind.is_open() {
                    let _ = self.skip.push(skip);
                }
            }
            Structure::Quote(kind) => {
                self.flush_block(out);
                self.styles.clear();
                if kind.is_close() {
                    self.quote_depth = self.quote_depth.saturating_sub(1);
                } else if kind.is_open() {
                    self.quote_depth = self.quote_depth.saturating_add(1);
                }
                self.cur.kind = self.active_block_kind();
                if kind.is_open() {
                    let style = self.element_style(name, attrs);
                    if style != InlineStyle::PLAIN {
                        self.styles.open(style);
                    }
                }
            }
            Structure::Pre(kind) => {
                self.flush_block(out);
                self.styles.clear();
                if kind.is_close() {
                    self.pre_depth = self.pre_depth.saturating_sub(1);
                } else if kind.is_open() {
                    self.pre_depth = self.pre_depth.saturating_add(1);
                }
                self.cur.kind = self.active_block_kind();
            }
            // A block boundary (open or close) ends the current block and sets
            // the kind of the next one; the writer drops an empty block. Emphasis
            // never crosses the boundary, so any still-open inline span is closed.
            Structure::Block(block_kind) => {
                self.flush_block(out);
                self.styles.clear();
                self.cur.kind = if matches!(block_kind, BlockKind::Paragraph) {
                    self.active_block_kind()
                } else {
                    block_kind
                };
                // A block element can itself carry emphasis via a CSS class or
                // inline style (`<p class="verse">`, `<blockquote
                // style="font-style:italic">`) — apply it to the whole block by
                // opening it on the freshly-cleared stack. It lasts until the next
                // block boundary clears it, so a nested styled block resets it;
                // the flat, common case is what this covers.
                if !kind.is_close() {
                    let style = self.element_style(name, attrs);
                    if style != InlineStyle::PLAIN {
                        self.styles.open(style);
                    }
                }
            }
            Structure::Rule => {
                self.flush_block(out);
                self.styles.clear();
                self.emit_rule(out);
                self.cur.kind = self.active_block_kind();
            }
            Structure::LineBreak => {
                if self.pre_depth > 0 {
                    self.push_pre_char('\n', out);
                } else {
                    self.cur.newline = true;
                    self.cur.pending_style = self.styles.current();
                }
            }
            // An inline (or unknown) element: each open pushes an element slot
            // carrying its emphasis — semantic (`<em>`) unioned with any CSS
            // class/inline emphasis — and each close pops one. A void element
            // (`<img>`) opens nothing. Tracking every element (not just the
            // emphasised ones) keeps nesting like `<i><span>…</span>…</i>`
            // balanced.
            Structure::NotStructural => {
                if !kind.is_close() {
                    self.note_image(name, attrs, out);
                }
                if inline::is_void(name) {
                    return;
                }
                if kind.is_close() {
                    self.styles.close();
                } else if kind.is_open() {
                    let style = inline::style_of(name)
                        .unwrap_or(InlineStyle::PLAIN)
                        .with(self.element_style(name, attrs));
                    self.styles.open(style);
                }
            }
        }
    }

    fn register_anchor(&mut self, hash: u32) {
        for tracked in &mut self.tracked {
            if let Tracked::Anchor(anchor) = tracked {
                if anchor.hash == hash && anchor.record.is_none() {
                    anchor.pending = true;
                }
            }
        }
    }

    fn note_record(&mut self) {
        for tracked in &mut self.tracked {
            if let Tracked::Anchor(anchor) = tracked {
                if anchor.pending {
                    anchor.record = Some(self.records);
                    anchor.pending = false;
                }
            }
        }
        self.records = self.records.saturating_add(1);
    }

    fn anchor_only(&self) -> bool {
        self.mode & 1 != 0
    }

    fn list_overflow(&self) -> u8 {
        self.mode >> 1
    }

    fn add_list_overflow(&mut self) {
        let overflow = self.list_overflow().saturating_add(1).min(0x7f);
        self.mode = (self.mode & 1) | (overflow << 1);
    }

    fn take_list_overflow(&mut self) -> bool {
        let overflow = self.list_overflow();
        if overflow == 0 {
            return false;
        }
        self.mode = (self.mode & 1) | ((overflow - 1) << 1);
        true
    }

    fn list_len(&self) -> usize {
        self.tracked
            .iter()
            .filter(|tracked| matches!(tracked, Tracked::List(_)))
            .count()
    }

    fn last_list(&self) -> Option<&ListState> {
        self.tracked.iter().rev().find_map(|tracked| match tracked {
            Tracked::List(list) => Some(list),
            Tracked::Anchor(_) => None,
        })
    }

    fn last_list_mut(&mut self) -> Option<&mut ListState> {
        self.tracked
            .iter_mut()
            .rev()
            .find_map(|tracked| match tracked {
                Tracked::List(list) => Some(list),
                Tracked::Anchor(_) => None,
            })
    }

    fn list_at_mut(&mut self, depth: usize) -> Option<&mut ListState> {
        self.tracked
            .iter_mut()
            .filter_map(|tracked| match tracked {
                Tracked::List(list) => Some(list),
                Tracked::Anchor(_) => None,
            })
            .nth(depth)
    }

    fn active_list_kind(&self) -> Option<BlockKind> {
        let list = self.last_list()?;
        list.item_open.then_some(BlockKind::ListItem {
            marker: list.marker,
            depth: self
                .list_len()
                .saturating_add(usize::from(self.list_overflow()))
                .saturating_sub(1)
                .min(u8::MAX as usize) as u8,
        })
    }

    fn active_block_kind(&self) -> BlockKind {
        if self.pre_depth > 0 {
            return BlockKind::Pre;
        }
        // ponytail: a quote nested inside an open list item keeps the list's
        // hanging indent instead of combining two decorations. Add orthogonal
        // block decorations only if real books need both at once.
        self.active_list_kind().unwrap_or_else(|| {
            if self.quote_depth == 0 {
                BlockKind::Paragraph
            } else {
                BlockKind::Quote(self.quote_depth.min(u8::MAX as u16) as u8)
            }
        })
    }

    fn element_style(&self, name: &str, attrs: &str) -> InlineStyle {
        match (&self.css, self.local_css.is_empty()) {
            (Some(base), true) => base.for_element(name, attrs),
            (Some(base), false) => base.for_element_with(&self.local_css, name, attrs),
            (None, _) => self.local_css.for_element(name, attrs),
        }
    }

    fn push_text(&mut self, text: &str, out: &mut Vec<u8>) {
        if let Some(table) = self.table.as_mut() {
            if table.push_text(text, out).is_err() {
                self.error = true;
            }
            return;
        }

        if self.pre_depth > 0 {
            self.push_text_chars(text, out);
            return;
        }

        let mut rest = text;
        while !rest.is_empty() {
            let ascii = rest
                .as_bytes()
                .iter()
                .position(|byte| !byte.is_ascii() || byte.is_ascii_whitespace() || *byte == b'\x0b')
                .unwrap_or(rest.len());
            if ascii > 0 {
                self.push_ascii(rest.get(..ascii).unwrap_or(""), out);
                rest = rest.get(ascii..).unwrap_or("");
                continue;
            }
            let Some(ch) = rest.chars().next() else {
                break;
            };
            self.push_char(ch, out);
            rest = rest.get(ch.len_utf8()..).unwrap_or("");
        }
    }

    /// Preserve character-wise whitespace handling for preformatted text.
    fn push_text_chars(&mut self, text: &str, out: &mut Vec<u8>) {
        for ch in text.chars() {
            self.push_char(ch, out);
        }
    }

    /// Append one borrowed run of non-whitespace ASCII bytes. The established
    /// capacity and split helpers still define allocation failure and record
    /// boundaries; this only replaces repeated UTF-8 decoding and one-byte
    /// `String::push` calls with bounded `push_str` copies.
    fn push_ascii(&mut self, mut text: &str, out: &mut Vec<u8>) {
        self.flush_pending_separator(out);
        let style = self.styles.current();
        while !text.is_empty() && !self.error {
            let room = MAX_BLOCK_TEXT.saturating_sub(self.cur.text.len());
            if room == 0 {
                self.split(out);
                self.cur.started = true;
                continue;
            }
            if !self.reserve_text() {
                return;
            }
            self.record_mark(style);
            let take = text.len().min(room);
            self.cur.text.push_str(text.get(..take).unwrap_or(""));
            self.cur.started = true;
            text = text.get(take..).unwrap_or("");
            if self.cur.text.len() >= MAX_BLOCK_TEXT {
                self.split(out);
                // `push_char` marks the block started after `append` returns,
                // including an exact-cap split whose retained tail is empty.
                self.cur.started = true;
            }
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
        if self.anchor_only() {
            self.note_anchor_image(out);
            return;
        }
        // A `data:` URI can never resolve against the archive, and its href
        // *is* the base64 payload — an owned copy of one was a multi-KB
        // *infallible* allocation at the decode trough (the 4380-byte panic
        // that froze the device mid-book, #53's idle variant). Over-long
        // path hrefs go with it: every owned href below the cap is a small
        // allocation the trough's shredded free list always has a hole for.
        // Dropping is survival, not support — rendering base64-embedded
        // images (streamed, never held as an owned payload) is issue #55.
        if href.is_empty()
            || href.len() > MAX_HREF
            || href
                .get(..5)
                .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
        {
            return;
        }
        let Some(href) = owned_href(href) else {
            return;
        };
        let alt = if name.eq_ignore_ascii_case("img") {
            owned_alt(super::attr(attrs, "alt"))
        } else {
            String::new()
        };
        if self.cur.started {
            self.note_inline_image(href, alt, out);
        } else {
            self.note_figure_image(href, alt, out);
        }
    }

    /// Preserve the block splitting effect of an image while an on-demand TOC
    /// scan skips its href allocation and pixel work. Figure records are
    /// ignored by fragment ordinals; inline images still occupy their invisible
    /// text sentinel, which can affect a long paragraph's continuation count.
    fn note_anchor_image(&mut self, out: &mut Vec<u8>) {
        if self.cur.started {
            self.flush_pending_separator(out);
            self.append(OBJECT_REPLACEMENT, self.styles.current(), out);
        } else {
            self.flush_block(out);
        }
    }

    /// A block-level figure: end the current block and remember the image's
    /// place in the record stream for the builder to splice a `KIND_IMAGE`
    /// record into. `false` = the entry could not be reserved (image dropped).
    fn note_figure_image(&mut self, href: String, alt: String, out: &mut Vec<u8>) -> bool {
        if !self.reserve_images(1) {
            return false; // dropping the image is the graceful failure
        }
        self.flush_block(out);
        let Ok(at) = u32::try_from(out.len()) else {
            return false;
        };
        self.images.push(PendingImage {
            at,
            record_at: at,
            href,
            alt,
        });
        true
    }

    fn reserve_images(&mut self, additional: usize) -> bool {
        if self.images.capacity() == 0 {
            self.images.try_reserve_exact(additional).is_ok()
        } else {
            self.images.try_reserve(additional).is_ok()
        }
    }

    /// An inline image: weave an invisible [`OBJECT_REPLACEMENT`] sentinel into
    /// the block text at the image's position and record its href, so the prose
    /// flows continuously and the builder can splice the resolved image into the
    /// paragraph's inline table. The block is *not* ended. `false` = the entry
    /// could not be reserved (image dropped).
    fn note_inline_image(&mut self, href: String, alt: String, out: &mut Vec<u8>) -> bool {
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
            return false; // dropping the image is the graceful failure
        }
        let at = self.cur.text.len() as u32;
        self.cur.inline.push((at, href, alt));
        // Append the invisible anchor. `append` may `split` at the size cap; the
        // entry just pushed is rebased alongside `marks` by `split`.
        self.append(OBJECT_REPLACEMENT, self.styles.current(), out);
        self.cur.started = true;
        true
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
        if let BlockKind::ListItem { depth, .. } = self.cur.kind {
            self.cur.kind = BlockKind::ListItem {
                marker: None,
                depth,
            };
        }
        self.cur.text.clear();
        self.cur.marks.clear();
        self.cur.inline.clear();
        self.cur.started = false;
    }

    /// Accumulate `<style>` text for CSS parsing, bounded: past [`MAX_STYLE_TEXT`]
    /// the tail is dropped (a book with a megabyte of inline CSS still decodes;
    /// it just parses the first chunk). A reservation failure surfaces as OOM.
    fn collect_style(&mut self, text: &str) {
        if self.anchor_only() {
            return; // style changes record bytes, never logical record ordinals
        }
        if self.style_buf.len() >= MAX_STYLE_TEXT {
            return;
        }
        if self.style_buf.try_reserve(text.len()).is_err() {
            self.error = true;
            return;
        }
        self.style_buf.push_str(text);
    }

    fn push_char(&mut self, ch: char, out: &mut Vec<u8>) {
        if self.pre_depth > 0 {
            self.push_pre_char(ch, out);
            return;
        }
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

    fn push_pre_char(&mut self, ch: char, out: &mut Vec<u8>) {
        if ch == '\n' && self.pre_cr {
            self.pre_cr = false;
            return;
        }
        self.pre_cr = ch == '\r';
        match ch {
            '\r' => self.append('\n', self.styles.current(), out),
            '\t' => {
                for _ in 0..4 {
                    self.append(' ', self.styles.current(), out);
                }
            }
            _ => self.append(ch, self.styles.current(), out),
        }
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
        if !self.reserve_text() {
            return;
        }
        // Open a new run at this offset if the emphasis just changed (the styling
        // recorded alongside — not inside — the text).
        self.record_mark(style);
        self.cur.text.push(ch);
        if self.cur.text.len() >= MAX_BLOCK_TEXT {
            self.split(out);
        }
    }

    /// Ensure the bounded block buffer has the same fixed headroom before any
    /// character or borrowed run is appended.
    fn reserve_text(&mut self) -> bool {
        if self.cur.text.capacity() < MAX_BLOCK_TEXT + MAX_CHAR {
            let want = (MAX_BLOCK_TEXT + MAX_CHAR).saturating_sub(self.cur.text.len());
            if self.cur.text.try_reserve(want).is_err() {
                crate::book::inflate::mark_sized(31, want);
                self.error = true;
                return false;
            }
        }
        true
    }

    /// Note a style boundary at the current text offset when the emphasis differs
    /// from the run in progress. Coalesced (no boundary when unchanged) and capped
    /// at [`MAX_MARKS`], so a style change per character can't grow the mark list
    /// without bound — past the cap the boundary is dropped and the prior run's
    /// style bleeds, a graceful loss only pathological markup reaches.
    fn record_mark(&mut self, style: InlineStyle) {
        if self.cur.marks.last().map(|mark| mark.style) == Some(style) {
            return;
        }
        if self.cur.marks.len() >= MAX_MARKS {
            return;
        }
        let at = self.cur.text.len() as u32;
        match self.cur.marks.try_reserve(1) {
            Ok(()) => {
                self.cur.marks.push(StyleMark { at, style });
            }
            Err(_) => self.error = true,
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
        if tail
            .try_reserve_exact(self.cur.text.len().saturating_sub(keep))
            .is_err()
        {
            crate::book::inflate::mark_sized(32, self.cur.text.len().saturating_sub(keep));
            self.error = true;
            return;
        }
        tail.push_str(self.cur.text.get(keep..).unwrap_or(""));
        self.cur.text.truncate(cut);
        self.cur.marks.retain(|mark| (mark.at as usize) < cut);
        self.emit_current(true, out);
        if let BlockKind::ListItem { depth, .. } = self.cur.kind {
            self.cur.kind = BlockKind::ListItem {
                marker: None,
                depth,
            };
        }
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
    fn partition_tail_inline(&mut self, cut: usize, keep: usize) -> Vec<(u32, String, String)> {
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
        for (off, href, alt) in core::mem::take(&mut self.cur.inline) {
            let o = off as usize;
            if o < cut {
                head.push((off, href, alt));
            } else if o >= keep {
                tail.push((off - keep as u32, href, alt));
            }
        }
        self.cur.inline = head;
        tail
    }

    /// Build the retained tail's style marks after a [`split`] at `keep`: the
    /// style active at the seam (as the leading offset-zero mark) followed by
    /// every original mark past `keep`, re-based to the tail's start.
    ///
    /// [`split`]: Self::split
    fn tail_marks(&mut self, keep: usize) -> Vec<StyleMark> {
        let mut marks = Vec::new();
        if marks.try_reserve(MAX_MARKS + 1).is_err() {
            // Degrade to unstyled tail rather than panic; `run_bounds` reads empty
            // marks as one PLAIN run.
            self.error = true;
            return marks;
        }
        marks.push(StyleMark {
            at: 0,
            style: self.style_at(keep),
        });
        for mark in &self.cur.marks {
            if (mark.at as usize) > keep {
                marks.push(StyleMark {
                    at: mark.at - keep as u32,
                    style: mark.style,
                });
            }
        }
        marks
    }

    /// The run style in force at byte `offset` — the last mark at or before it.
    fn style_at(&self, offset: usize) -> InlineStyle {
        self.cur
            .marks
            .iter()
            .take_while(|mark| (mark.at as usize) <= offset)
            .last()
            .map_or(InlineStyle::PLAIN, |mark| mark.style)
    }

    /// The byte index to cut the current text at, and where the remainder
    /// resumes — the last whitespace (dropped at the seam) so a word is not
    /// broken, or a hard char-boundary cut for a single over-long word.
    fn split_point(&self) -> (usize, usize) {
        let text = &self.cur.text;
        if self.pre_depth > 0 {
            let mut cut = MAX_BLOCK_TEXT.min(text.len());
            while cut > 0 && !text.is_char_boundary(cut) {
                cut -= 1;
            }
            return (cut, cut);
        }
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
        self.pre_cr = false;
    }

    fn emit_current(&mut self, continues: bool, out: &mut Vec<u8>) {
        let record_at = out.len();
        // Placeholder inline entries — dimensions resolved later by the cache
        // builder, which patches each slot in place once its image decodes.
        // `cur.inline` is bounded at `MAX_INLINE_IMAGES`, the Vec's capacity.
        let mut inline: heapless::Vec<InlineImage, MAX_INLINE_IMAGES> = heapless::Vec::new();
        for &(at, _, _) in &self.cur.inline {
            let _ = inline.push(InlineImage {
                at,
                image: ImageRef {
                    id: ImageId::NONE,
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
            BlockKind::Pre => {
                structured::write_pre(out, &self.cur.text, &self.cur.marks, &inline, continues)
            }
            BlockKind::Heading(level) => structured::write_heading(
                out,
                level,
                &self.cur.text,
                &self.cur.marks,
                &inline,
                continues,
            ),
            BlockKind::Quote(depth) => structured::write_quote(
                out,
                depth,
                &self.cur.text,
                &self.cur.marks,
                &inline,
                continues,
            ),
            BlockKind::ListItem { marker, depth } => structured::write_list_item(
                out,
                marker,
                depth,
                &self.cur.text,
                &self.cur.marks,
                &inline,
                continues,
            ),
        };
        if res.is_err() {
            crate::book::inflate::mark(33);
            self.error = true;
            return;
        }
        self.note_record();
        if let BlockKind::ListItem {
            marker: Some(_),
            depth,
        } = self.cur.kind
        {
            if let Some(list) = self.list_at_mut(depth as usize) {
                list.marker = None;
            }
        }
        // Record a pending inline image at each placeholder slot's id-field, so
        // the builder patches resolved dimensions in place once decoded. The
        // record was just appended, so `out.len()` is exactly its end.
        let count = self.cur.inline.len();
        let keep_images = self.reserve_images(count);
        if keep_images {
            for (index, (_, href, alt)) in self.cur.inline.drain(..).enumerate() {
                let Ok(at) =
                    u32::try_from(structured::inline_id_field_offset(out.len(), count, index))
                else {
                    continue;
                };
                let Ok(record_at) = u32::try_from(record_at) else {
                    continue;
                };
                self.images.push(PendingImage {
                    at,
                    record_at,
                    href,
                    alt,
                });
            }
        } else {
            // The already-encoded slots remain tombstones; dropping just their
            // hrefs preserves readable prose under allocation pressure.
            self.cur.inline.clear();
        }
    }

    fn emit_rule(&mut self, out: &mut Vec<u8>) {
        if structured::write_rule(out).is_err() {
            self.error = true;
        } else {
            self.note_record();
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
const MAX_ALT: usize = 256;

fn owned_href(href: &str) -> Option<String> {
    let mut owned = String::new();
    owned.try_reserve_exact(href.len()).ok()?;
    owned.push_str(href);
    Some(owned)
}

fn owned_alt(raw: Option<&str>) -> String {
    let Some(raw) = raw.map(str::trim).filter(|alt| !alt.is_empty()) else {
        return String::new();
    };
    let mut alt = String::new();
    if alt.try_reserve_exact(raw.len().min(MAX_ALT)).is_err() {
        return alt;
    }
    let mut rest = raw;
    while !rest.is_empty() && alt.len() < MAX_ALT {
        let (consumed, ch) = if rest.starts_with('&') {
            match entity_span(rest, true) {
                Some((consumed, Some(ch))) => (consumed, ch),
                _ => {
                    let ch = rest.chars().next().unwrap_or(' ');
                    (ch.len_utf8(), ch)
                }
            }
        } else {
            let ch = rest.chars().next().unwrap_or(' ');
            (ch.len_utf8(), ch)
        };
        let ch = if ch.is_control() { ' ' } else { ch };
        if alt.len() + ch.len_utf8() > MAX_ALT {
            break;
        }
        alt.push(ch);
        rest = rest.get(consumed..).unwrap_or("");
    }
    alt
}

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
        name, attrs, kind, ..
    } = tag
    else {
        return false;
    };
    if kind.is_close() {
        return false;
    }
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
const MAX_LIST_DEPTH: usize = 8;

#[derive(Clone, Copy)]
struct ListState {
    ordered: bool,
    next: i32,
    item_open: bool,
    marker: Option<ListMarker>,
}

/// The block currently being accumulated: its kind, its collapsed text with the
/// inline-style boundaries over it, and the pending-whitespace state that
/// collapses source spacing within it.
struct CurBlock {
    kind: BlockKind,
    /// Accumulated run text, kept at or under `MAX_BLOCK_TEXT` by [`split`].
    ///
    /// [`split`]: BlockEmitter::split
    text: String,
    /// Inline-style boundaries over `text`, coalesced and capped at
    /// [`MAX_MARKS`]. The styling kept beside the text,
    /// not woven into it, so the whitespace/split logic stays text-only.
    marks: Vec<StyleMark>,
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
    inline: Vec<(u32, String, String)>,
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

    use std::alloc::Layout;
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
        marker: Option<ListMarker>,
        depth: u8,
    }

    /// Drive `finish` to completion the way the cache builder does: drain the
    /// decoded `data:` payload bytes at every stop. Returns the drained bytes.
    fn finish_all(emitter: &mut BlockEmitter, out: &mut Vec<u8>) -> Vec<u8> {
        let mut data = Vec::new();
        loop {
            let done = emitter.finish(out);
            data.extend_from_slice(emitter.data_bytes());
            emitter.clear_data();
            if done {
                return data;
            }
        }
    }

    /// Run the emitter over `input` (as one chunk) and decode the records back
    /// into blocks — the round trip the reader actually performs.
    fn blocks(input: &str) -> Vec<Blk> {
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        emitter.push(input, &mut out);
        finish_all(&mut emitter, &mut out);
        assert!(!emitter.out_of_memory(), "emitter must not OOM in tests");
        decode(&out)
    }

    #[test]
    fn requested_fragment_ids_track_their_block_ordinals() {
        let first = crate::book::fnv32(b"first");
        let second = crate::book::fnv32(b"second");
        let rule = crate::book::fnv32(b"rule");
        let mut emitter = BlockEmitter::with_anchor_hashes(None, [first, second, rule].into_iter());
        let mut out = Vec::new();
        emitter.push(
            "<p>Before</p><h1 id='first'>First</h1>\
             <p><span id='second'>Second</span></p><hr id='rule'/>",
            &mut out,
        );
        finish_all(&mut emitter, &mut out);

        assert_eq!(emitter.anchor_record(first), Some(1));
        assert_eq!(emitter.anchor_record(second), Some(2));
        assert_eq!(emitter.anchor_record(rule), Some(3));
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
            let (kind, text, marker, depth): (&'static str, String, Option<ListMarker>, u8) =
                match &read.block {
                    Block::Paragraph(t) => ("p", t.runs.iter().map(|r| r.text).collect(), None, 0),
                    Block::Pre(t) => ("pre", t.runs.iter().map(|r| r.text).collect(), None, 0),
                    Block::Heading { level, text } => {
                        let k = match level {
                            1 => "h1",
                            2 => "h2",
                            _ => "h",
                        };
                        (k, text.runs.iter().map(|r| r.text).collect(), None, 0)
                    }
                    Block::ListItem {
                        marker,
                        depth,
                        text,
                    } => (
                        "li",
                        text.runs.iter().map(|r| r.text).collect(),
                        *marker,
                        *depth,
                    ),
                    Block::Quote { depth, text } => (
                        "quote",
                        text.runs.iter().map(|r| r.text).collect(),
                        None,
                        *depth,
                    ),
                    Block::ListEnd => ("list-end", String::new(), None, 0),
                    Block::Caption(text) => (
                        "caption",
                        text.runs.iter().map(|r| r.text).collect(),
                        None,
                        0,
                    ),
                    Block::TableRow(row) => (
                        "table-row",
                        row.cells
                            .iter()
                            .map(|cell| cell.text)
                            .collect::<std::vec::Vec<_>>()
                            .join("|"),
                        None,
                        0,
                    ),
                    Block::TableCell { text, .. } => (
                        "table-cell",
                        text.runs.iter().map(|r| r.text).collect(),
                        None,
                        0,
                    ),
                    Block::TableEnd => ("table-end", String::new(), None, 0),
                    Block::Rule => ("rule", String::new(), None, 0),
                    _ => ("other", String::new(), None, 0),
                };
            out.push(Blk {
                kind,
                text,
                marker,
                depth,
            });
            at = read.next;
        }
        out
    }

    fn blk(kind: &'static str, text: &str) -> Blk {
        Blk {
            kind,
            text: text.to_string(),
            marker: None,
            depth: 0,
        }
    }

    fn li(marker: ListMarker, depth: u8, text: &str) -> Blk {
        Blk {
            kind: "li",
            text: text.to_string(),
            marker: Some(marker),
            depth,
        }
    }

    fn quote(depth: u8, text: &str) -> Blk {
        Blk {
            kind: "quote",
            text: text.to_string(),
            marker: None,
            depth,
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
    fn pre_preserves_spaces_lines_and_tabs() {
        assert_eq!(
            blocks("<pre>  one\r\n\ttwo\n    three</pre><p>after</p>"),
            std::vec![blk("pre", "  one\n    two\n    three"), blk("p", "after"),]
        );
    }

    #[test]
    fn a_pre_longer_than_one_record_loses_no_whitespace() {
        let source = std::format!("  start\n{}\n  end", " ".repeat(MAX_BLOCK_TEXT + 20));
        let html = std::format!("<pre>{source}</pre>");
        let got = blocks(&html);
        assert!(got.len() > 1, "the pre must cross a record boundary");
        assert!(got.iter().all(|block| block.kind == "pre"));
        assert_eq!(
            got.iter()
                .map(|block| block.text.as_str())
                .collect::<String>(),
            source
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
    fn lists_keep_markers_numbering_and_nesting() {
        assert_eq!(
            blocks(
                "<h1>Title</h1><ol start='-2'><li><p>minus two</p></li>\
                 <li value='7'><p>seven</p><ul><li><div>nested</div></li></ul></li>\
                 <li>eight</li></ol>"
            ),
            std::vec![
                blk("h1", "Title"),
                li(ListMarker::Ordinal(-2), 0, "minus two"),
                li(ListMarker::Ordinal(7), 0, "seven"),
                li(ListMarker::Bullet, 1, "nested"),
                li(ListMarker::Ordinal(8), 0, "eight"),
                blk("list-end", ""),
            ]
        );
    }

    #[test]
    fn blockquotes_keep_paragraphs_nesting_and_inline_styles() {
        use crate::doc::InlineStyle;

        assert_eq!(
            blocks(
                "<p>Before.</p><blockquote><p>One.</p>\
                 <blockquote><p><em>Nested.</em></p></blockquote>\
                 <p>Two.</p></blockquote><p>After.</p>"
            ),
            std::vec![
                blk("p", "Before."),
                quote(1, "One."),
                quote(2, "Nested."),
                quote(1, "Two."),
                blk("p", "After."),
            ]
        );
        assert_eq!(
            styled("<blockquote><p>plain <em>slanted</em></p></blockquote>"),
            std::vec![std::vec![
                run("plain ", InlineStyle::PLAIN),
                run("slanted", InlineStyle::ITALIC),
            ]]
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
    fn tables_keep_grid_caption_colspan_nested_and_stacked_content() {
        let html = "<table><caption>Useful caption</caption>\
            <tr><th colspan='2'>Header</th></tr>\
            <tr><td>A</td><td>Nested <table/><table><tr><td>B</td><td>C</td></tr></table>\
            <img src='data:image/png;base64,AAAA'/><script>junk</script> tail</td></tr>\
            </table>\
            <table><tr><td>1</td><td>2</td><td>3</td><td>4</td><td>5</td>\
            <td>6</td><td>7</td><td>8</td><td>9</td></tr></table>";
        assert_eq!(
            blocks(html),
            std::vec![
                blk("caption", "Useful caption"),
                blk("table-row", "Header"),
                blk("table-row", "A|Nested B C tail"),
                blk("table-end", ""),
                blk("table-cell", "1"),
                blk("table-cell", "2"),
                blk("table-cell", "3"),
                blk("table-cell", "4"),
                blk("table-cell", "5"),
                blk("table-cell", "6"),
                blk("table-cell", "7"),
                blk("table-cell", "8"),
                blk("table-cell", "9"),
                blk("table-end", ""),
            ]
        );
    }

    #[test]
    fn a_refused_table_state_allocation_surfaces_as_oom() {
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        crate::book::with_refused_next(|| emitter.push("<table>", &mut out));
        assert!(emitter.out_of_memory());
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
        finish_all(&mut emitter, &mut out);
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
        finish_all(&mut emitter, &mut out);
        assert_eq!(decode(&out), std::vec![blk("p", "a & b")]);
    }

    #[derive(Debug, PartialEq, Eq)]
    struct ExactOutput {
        records: Vec<u8>,
        images: Vec<(u32, u32, String, String)>,
    }

    #[derive(Clone, Copy)]
    enum TextPath {
        Bulk,
        Character,
    }

    enum ExactStep<'a> {
        Markup(&'a str),
        Text(&'a str),
    }

    /// The pre-optimization text path, kept entirely in the test module as the
    /// byte-for-byte differential oracle.
    fn push_text_character(emitter: &mut BlockEmitter, text: &str, out: &mut Vec<u8>) {
        if let Some(table) = emitter.table.as_mut() {
            if table.push_text(text, out).is_err() {
                emitter.error = true;
            }
            return;
        }
        for ch in text.chars() {
            emitter.push_char(ch, out);
        }
    }

    /// Drive text through either implementation while tags and entities use
    /// the real parser, retaining exact record bytes and image patch metadata.
    fn exact_output(steps: &[ExactStep<'_>], chunk: usize, path: TextPath) -> ExactOutput {
        let mut emitter = BlockEmitter::new();
        let mut records = Vec::new();
        let mut images = Vec::new();
        let drain_images =
            |emitter: &mut BlockEmitter, images: &mut Vec<(u32, u32, String, String)>| {
                images.extend(
                    emitter
                        .take_images()
                        .into_iter()
                        .map(|image| (image.at, image.record_at, image.href, image.alt)),
                );
            };

        for step in steps {
            match step {
                ExactStep::Markup(markup) => emitter.push(markup, &mut records),
                ExactStep::Text(text) => {
                    let mut rest = *text;
                    while !rest.is_empty() {
                        let mut take = chunk.min(rest.len());
                        while take > 0 && !rest.is_char_boundary(take) {
                            take -= 1;
                        }
                        if take == 0 {
                            take = rest.chars().next().map_or(0, char::len_utf8);
                        }
                        let piece = rest.get(..take).unwrap_or("");
                        match path {
                            TextPath::Bulk => emitter.push_text(piece, &mut records),
                            TextPath::Character => {
                                push_text_character(&mut emitter, piece, &mut records);
                            }
                        }
                        rest = rest.get(take..).unwrap_or("");
                    }
                }
            }
            drain_images(&mut emitter, &mut images);
            while emitter.backlog() {
                emitter.resume(&mut records);
                drain_images(&mut emitter, &mut images);
            }
        }
        loop {
            let done = emitter.finish(&mut records);
            assert!(emitter.data_bytes().is_empty(), "fixture has no data URI");
            drain_images(&mut emitter, &mut images);
            if done {
                break;
            }
        }
        assert!(!emitter.out_of_memory(), "emitter must not OOM in tests");
        ExactOutput { records, images }
    }

    #[test]
    fn bulk_ascii_matches_the_character_loop_byte_for_byte() {
        use ExactStep::{Markup, Text};

        let exact_cap = "x".repeat(MAX_BLOCK_TEXT);
        let multibyte_tail = std::format!("a {}😀tail", "x".repeat(4093));
        let multi_prefix = "a".repeat(MAX_BLOCK_TEXT - 2);
        let multi_body = "d".repeat(MAX_BLOCK_TEXT * 2 + 17);
        let cases = std::vec![
            std::vec![
                Markup("<p>"),
                Text("  alpha\tbeta\x0bvertical "),
                Markup("&amp;"),
                Text(" "),
                Markup("<b>"),
                Text("bold "),
                Markup("</b>"),
                Text("plain"),
                Markup("<br>"),
                Text("next"),
                Markup("&nbsp;"),
                Text("word  "),
                Markup("</p>"),
            ],
            std::vec![
                Markup("<pre>"),
                Text(" ASCII\tline\r\ncafé　tail"),
                Markup("</pre><table><caption>"),
                Text("Cap α"),
                Markup("</caption><tr><th>"),
                Text("A\tB"),
                Markup("</th><td>"),
                Text("café　x"),
                Markup("</td></tr></table><p>"),
                Text("zéro　done "),
                Markup("&#x2014;"),
                Text(" fin"),
                Markup("</p>"),
            ],
            std::vec![
                Markup("<p>"),
                Text("before "),
                Markup("<em>"),
                Text("styled"),
                Markup("<img src='inline.png' alt='i'>"),
                Text(" after"),
                Markup("</em></p><img src='figure.png' alt='f'><p>"),
                Text("end"),
                Markup("</p>"),
            ],
            std::vec![Markup("<p>"), Text(&exact_cap), Markup("</p>")],
            std::vec![Markup("<p>"), Text(&multibyte_tail), Markup("</p>")],
            std::vec![
                Markup("<p>"),
                Text(&multi_prefix),
                Markup("<b>"),
                Text("BC"),
                Markup("<img src='inline.png' alt='inline'>"),
                Text(&multi_body),
                Markup("</b>"),
                Text(" tail"),
                Markup("</p><img src='figure.png' alt='figure'><p>"),
                Text("end"),
                Markup("</p>"),
            ],
        ];

        for (case, steps) in cases.iter().enumerate() {
            for chunk in [usize::MAX, 7] {
                let optimized = exact_output(steps, chunk, TextPath::Bulk);
                let reference = exact_output(steps, chunk, TextPath::Character);
                let first_diff = optimized
                    .records
                    .iter()
                    .zip(&reference.records)
                    .position(|(left, right)| left != right);
                assert_eq!(
                    optimized.images, reference.images,
                    "case {case}, chunk {chunk}"
                );
                assert_eq!(
                    optimized.records.len(),
                    reference.records.len(),
                    "record length: case {case}, chunk {chunk}",
                );
                assert_eq!(first_diff, None, "record bytes: case {case}, chunk {chunk}",);
            }
        }
    }

    /// Decode `input` into each block's `(text, style)` runs — the styling the
    /// round trip preserves, which [`decode`] flattens away.
    fn styled(input: &str) -> Vec<Vec<(String, crate::doc::InlineStyle)>> {
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        emitter.push(input, &mut out);
        finish_all(&mut emitter, &mut out);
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
        let mut emitter = BlockEmitter::with_css(Some(
            super::super::css::SharedEmphasis::try_new(emphasis).expect("shared emphasis"),
        ));
        let mut out = Vec::new();
        emitter.push(input, &mut out);
        finish_all(&mut emitter, &mut out);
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
        finish_all(&mut emitter, &mut out);
        let images = emitter.take_images();
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].href, "pics/a.jpg");
        assert_eq!(images[1].href, "b.png");
        // Both offsets fall between the records around them: after "before",
        // before "after" — and in order.
        assert!(images[0].at <= images[1].at);
        assert!((images[1].at as usize) < out.len());
        // Draining twice yields nothing new.
        assert!(emitter.take_images().is_empty());
    }

    #[test]
    fn refused_figure_href_allocation_drops_only_the_image() {
        let mut href = "f".repeat(300);
        href.push_str(".png");
        let html = std::format!("<p>before</p><img src=\"{href}\"/><p>after</p>");
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        let ((), refused) = crate::book::with_refused_layout(
            Layout::array::<u8>(href.len()).expect("href layout"),
            || emitter.push(&html, &mut out),
        );
        finish_all(&mut emitter, &mut out);

        assert!(refused, "the owned href allocation was exercised");
        assert!(!emitter.out_of_memory(), "an image OOM is recoverable");
        assert!(emitter.take_images().is_empty());
        assert_eq!(
            decode(&out),
            std::vec![blk("p", "before"), blk("p", "after")]
        );
    }

    #[test]
    fn refused_inline_href_allocation_leaves_plain_prose() {
        let mut href = "i".repeat(300);
        href.push_str(".png");
        let html = std::format!("<p>before <img src=\"{href}\"/> after</p>");
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        let ((), refused) = crate::book::with_refused_layout(
            Layout::array::<u8>(href.len()).expect("href layout"),
            || emitter.push(&html, &mut out),
        );
        finish_all(&mut emitter, &mut out);

        assert!(refused, "the owned href allocation was exercised");
        assert!(!emitter.out_of_memory(), "an image OOM is recoverable");
        assert!(emitter.take_images().is_empty());
        assert_eq!(decode(&out), std::vec![blk("p", "before after")]);
    }

    #[test]
    fn emitting_an_inline_image_moves_its_href_without_reallocating() {
        let mut href = "m".repeat(300);
        href.push_str(".png");
        let open = std::format!("<p>a<img src=\"{href}\"/>b");
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        emitter.push(&open, &mut out);

        let ((), refused) = crate::book::with_refused_layout(
            Layout::array::<u8>(href.len()).expect("href layout"),
            || emitter.push("</p>", &mut out),
        );

        assert!(!refused, "emission must move, not clone, the owned href");
        let images = emitter.take_images();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].href, href);
        assert!(images[0].is_inline());
    }

    #[test]
    fn consecutive_round_trip_image_batches_reuse_one_vector() {
        let mut emitter = BlockEmitter::new();
        let mut batch = Vec::new();
        let mut out = Vec::new();

        emitter.push("<img src=\"a.png\"/>", &mut out);
        emitter.swap_images(&mut batch);
        assert_eq!(batch.len(), 1);
        batch.clear();
        emitter.swap_images(&mut batch);

        for html in ["<img src=\"b.png\"/>", "<img src=\"c.png\"/>"] {
            let ((), allocations) = crate::book::count_allocations(|| {
                emitter.push(html, &mut out);
                emitter.swap_images(&mut batch);
            });
            assert_eq!(batch.len(), 1);
            assert_eq!(
                allocations, 1,
                "only the href String allocates after the batch vector warms"
            );
            batch.clear();
            emitter.swap_images(&mut batch);
        }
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
        finish_all(&mut emitter, &mut out);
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
    fn borrowed_push_leaves_capped_markup_in_the_callers_buffer() {
        let input = figure_dense();
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        let mut images = Vec::new();
        let mut at = 0;
        while at < input.len() {
            let used = emitter.push_borrowed(input.get(at..).unwrap(), &mut out);
            assert!(used > 0);
            at += used;
            images.extend(emitter.take_images());
            assert!(emitter.parked.is_empty());
        }
        finish_all(&mut emitter, &mut out);
        images.extend(emitter.take_images());
        assert_eq!(images.len(), 30);
        assert!(!emitter.out_of_memory());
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
        finish_all(&mut emitter, &mut out);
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
        finish_all(&mut emitter, &mut out);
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
        assert!(images[0].is_inline(), "a mid-paragraph image is inline");
        assert_eq!(images[0].href, "x.png");
    }

    #[test]
    fn image_alt_text_is_decoded_and_bounded() {
        let (_, images) = blocks_and_images("<img src=\"missing.webp\" alt=\"Map &amp; legend\"/>");
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].alt, "Map & legend");

        let long = "é".repeat(MAX_ALT);
        let (_, images) =
            blocks_and_images(&std::format!("<img src=\"missing.webp\" alt=\"{long}\"/>"));
        assert_eq!(images[0].alt.len(), MAX_ALT);
        assert!(images[0].alt.is_char_boundary(images[0].alt.len()));
    }

    #[test]
    fn an_image_between_paragraphs_is_a_figure() {
        // No visible text is open when the `<img>` arrives, so it is a
        // block-level figure: the two paragraphs stay separate and carry no
        // sentinel, and the image is not inline.
        let (blocks, images) = blocks_and_images("<p>a</p><img src=\"x.png\"><p>b</p>");
        assert_eq!(blocks, std::vec![blk("p", "a"), blk("p", "b")]);
        assert_eq!(images.len(), 1);
        assert!(!images[0].is_inline(), "a between-blocks image is a figure");
    }

    #[test]
    fn an_image_at_paragraph_start_is_a_figure() {
        // Leading image, no text emitted yet: a figure, and the following text
        // is a plain paragraph with no sentinel.
        let (blocks, images) = blocks_and_images("<p><img src=\"x.png\">text</p>");
        assert_eq!(blocks, std::vec![blk("p", "text")]);
        assert_eq!(images.len(), 1);
        assert!(!images[0].is_inline());
    }

    #[test]
    fn a_heading_flows_an_inline_image() {
        let (blocks, images) = blocks_and_images("<h2>Ch<img src=\"x.png\">apter</h2>");
        assert_eq!(blocks, std::vec![blk("h2", "Ch\u{FFFC}apter")]);
        assert_eq!(images.len(), 1);
        assert!(images[0].is_inline());
    }

    #[test]
    fn a_space_before_an_inline_image_survives_as_a_word_break() {
        // "a <img>b" keeps the space before the image (word-spacing must not be
        // swallowed by the sentinel), and none after (the source has none).
        let (blocks, images) = blocks_and_images("<p>a <img src=\"x.png\">b</p>");
        assert_eq!(blocks, std::vec![blk("p", "a \u{FFFC}b")]);
        assert!(images[0].is_inline());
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
        let inline_count = images.iter().filter(|i| i.is_inline()).count();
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
        finish_all(&mut emitter, &mut out);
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
        finish_all(&mut emitter, &mut out);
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
        finish_all(&mut emitter, &mut out);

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

    /// Standard base64 (padded) — the encoder the fixtures embed payloads with.
    fn base64(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b = [
                chunk.first().copied().unwrap_or(0),
                chunk.get(1).copied().unwrap_or(0),
                chunk.get(2).copied().unwrap_or(0),
            ];
            let idx = [
                b[0] >> 2,
                (b[0] << 4 | b[1] >> 4) & 0x3F,
                (b[1] << 2 | b[2] >> 6) & 0x3F,
                b[2] & 0x3F,
            ];
            for (i, &v) in idx.iter().enumerate() {
                if i <= chunk.len() {
                    out.push(ALPHABET[v as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    /// Everything one full drive of the emitter produced, draining the data
    /// channel at every stop the way the cache builder does. `step` is the
    /// push-chunk size (chunk seams land everywhere when it is small).
    struct Driven {
        blocks: Vec<Blk>,
        pending: Vec<PendingImage>,
        /// Concatenated decoded payload bytes, in drain order.
        data: Vec<u8>,
        abandoned: bool,
        /// How many drain stops handed bytes over (the bounded-hop count).
        drains: usize,
    }

    fn drive(input: &str, step: usize) -> Driven {
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        let mut driven = Driven {
            blocks: Vec::new(),
            pending: Vec::new(),
            data: Vec::new(),
            abandoned: false,
            drains: 0,
        };
        let drain = |emitter: &mut BlockEmitter, driven: &mut Driven| {
            driven.abandoned |= emitter.take_data_abandoned();
            if !emitter.data_bytes().is_empty() {
                driven.drains += 1;
                driven.data.extend_from_slice(emitter.data_bytes());
                emitter.clear_data();
            }
            driven.pending.extend(emitter.take_images());
        };
        let mut fed = input;
        while !fed.is_empty() {
            let mut n = step.min(fed.len());
            while !fed.is_char_boundary(n) {
                n -= 1;
            }
            emitter.push(fed.get(..n).unwrap_or(""), &mut out);
            fed = fed.get(n..).unwrap_or("");
            // The builder's slice loop: drain, resume, until no backlog.
            loop {
                drain(&mut emitter, &mut driven);
                if !emitter.backlog() {
                    break;
                }
                emitter.resume(&mut out);
            }
        }
        loop {
            let done = emitter.finish(&mut out);
            drain(&mut emitter, &mut driven);
            if done {
                break;
            }
        }
        assert!(!emitter.out_of_memory(), "emitter must not OOM in tests");
        driven.blocks = decode(&out);
        driven
    }

    /// Parse the synthetic `data:#<id>:<len>` href of a completed data image.
    fn data_pending(p: &PendingImage) -> (u32, u64) {
        let rest = p.href.strip_prefix("data:#").expect("data href");
        let (id, len) = rest.split_once(':').expect("id:len");
        (
            u32::from_str_radix(id, 16).expect("hex id"),
            len.parse().expect("len"),
        )
    }

    #[test]
    fn a_small_data_uri_figure_streams_its_payload_and_pends_an_image() {
        let payload: Vec<u8> = (0..600u32).map(|i| (i % 251) as u8).collect();
        let html = std::format!(
            "<p>before</p><img src=\"data:image/png;base64,{}\"/><p>after</p>",
            base64(&payload)
        );
        let driven = drive(&html, usize::MAX);
        assert_eq!(
            driven.blocks,
            std::vec![blk("p", "before"), blk("p", "after")],
            "prose around the figure is untouched"
        );
        assert_eq!(driven.data, payload, "decoded bytes cross exactly");
        assert!(!driven.abandoned);
        assert_eq!(driven.pending.len(), 1);
        let pending = driven.pending.first().expect("one pending image");
        assert!(!pending.is_inline(), "between blocks: a figure");
        let (_, len) = data_pending(pending);
        assert_eq!(len, payload.len() as u64);
    }

    #[test]
    fn a_mid_paragraph_data_uri_becomes_an_inline_image() {
        let payload = [7u8; 90];
        let html = std::format!(
            "<p>x <img src=\"data:image/jpeg;base64,{}\"/> y</p>",
            base64(&payload)
        );
        let driven = drive(&html, usize::MAX);
        assert_eq!(driven.data, payload);
        let pending = driven.pending.first().expect("one pending image");
        assert!(pending.is_inline(), "mid-paragraph: an inline slot");
        // The sentinel keeps the prose flowing as one block.
        assert_eq!(
            driven.blocks,
            std::vec![blk("p", std::format!("x {OBJECT_REPLACEMENT} y").as_str())]
        );
    }

    #[test]
    fn the_id_and_bytes_are_identical_across_chunk_seams() {
        let payload: Vec<u8> = (0..5000u32)
            .map(|i| (i.wrapping_mul(31) % 256) as u8)
            .collect();
        let html = std::format!(
            "<p>a</p><img src=\"data:image/png;base64,{}\"/>",
            base64(&payload)
        );
        let whole = drive(&html, usize::MAX);
        let seamed = drive(&html, 7); // every token and quad split somewhere
        assert_eq!(whole.data, payload);
        assert_eq!(seamed.data, payload, "seam-fed payload decodes identically");
        assert_eq!(
            data_pending(whole.pending.first().expect("whole pending")),
            data_pending(seamed.pending.first().expect("seamed pending")),
            "content id is chunking-independent"
        );
    }

    #[test]
    fn a_payload_larger_than_the_buffer_crosses_in_bounded_hops() {
        let payload: Vec<u8> = (0..3 * DATA_BUF).map(|i| (i % 253) as u8).collect();
        let html = std::format!("<img src=\"data:image/png;base64,{}\"/>", base64(&payload));
        let driven = drive(&html, usize::MAX);
        assert_eq!(driven.data, payload, "hops reassemble the payload exactly");
        assert!(
            driven.drains > 2,
            "a {} byte payload must cross in several hops, got {}",
            payload.len(),
            driven.drains
        );
        let (_, len) = data_pending(driven.pending.first().expect("pending"));
        assert_eq!(len, payload.len() as u64);
    }

    #[test]
    fn a_data_uri_longer_than_the_carry_cap_never_dumps_as_prose() {
        // Before #55 a data tag longer than MAX_CARRY overflowed the stuck-
        // token dump and its base64 spilled into the book as visible text.
        let payload = [42u8; 3 * MAX_CARRY / 2];
        let html = std::format!(
            "<p>before</p><img src=\"data:image/png;base64,{}\"/><p>after</p>",
            base64(&payload)
        );
        let driven = drive(&html, 1024);
        assert_eq!(
            driven.blocks,
            std::vec![blk("p", "before"), blk("p", "after")],
            "no payload text leaks into the prose"
        );
        assert_eq!(driven.data, payload);
    }

    #[test]
    fn two_data_images_in_one_chunk_both_pend_with_separate_payloads() {
        let first = [1u8; 60];
        let second = [2u8; 90];
        let html = std::format!(
            "<img src=\"data:image/png;base64,{}\"/><img src=\"data:image/png;base64,{}\"/>",
            base64(&first),
            base64(&second)
        );
        let driven = drive(&html, usize::MAX);
        assert_eq!(driven.pending.len(), 2);
        // Payload bytes arrive in document order across the two drain stops.
        let mut expected = std::vec::Vec::new();
        expected.extend_from_slice(&first);
        expected.extend_from_slice(&second);
        assert_eq!(driven.data, expected);
        let (id_a, len_a) = data_pending(driven.pending.first().expect("first"));
        let (id_b, len_b) = data_pending(driven.pending.get(1).expect("second"));
        assert_eq!((len_a, len_b), (60, 90));
        assert_ne!(id_a, id_b, "distinct payloads get distinct ids");
    }

    #[test]
    fn identical_payloads_share_one_id() {
        let payload = [9u8; 120];
        let one = base64(&payload);
        let html = std::format!(
            "<img src=\"data:image/png;base64,{one}\"/><img src=\"data:image/png;base64,{one}\"/>"
        );
        let driven = drive(&html, usize::MAX);
        assert_eq!(driven.pending.len(), 2);
        assert_eq!(
            data_pending(driven.pending.first().expect("first")),
            data_pending(driven.pending.get(1).expect("second")),
            "same payload, same id — decodes once"
        );
    }

    #[test]
    fn an_unsupported_data_mediatype_is_eaten_silently() {
        let html = std::format!(
            "<p>a</p><img src=\"data:image/webp;base64,{}\"/><p>b</p>",
            base64(&[3u8; 4000])
        );
        let driven = drive(&html, 512);
        assert_eq!(driven.blocks, std::vec![blk("p", "a"), blk("p", "b")]);
        assert!(driven.pending.is_empty(), "no image pends");
        assert!(driven.data.is_empty(), "nothing decodes");
        assert!(!driven.abandoned, "nothing crossed, nothing to abandon");
    }

    #[test]
    fn malformed_base64_drops_the_image_and_flags_handed_over_bytes() {
        // Valid prefix (enough to cross one buffer hop), then garbage.
        let good = base64(&[5u8; 3 * DATA_BUF]);
        let html = std::format!("<p>a</p><img src=\"data:image/png;base64,{good}!!!!\"/><p>b</p>");
        let driven = drive(&html, usize::MAX);
        assert_eq!(
            driven.blocks,
            std::vec![blk("p", "a"), blk("p", "b")],
            "prose survives"
        );
        assert!(driven.pending.is_empty(), "the image is dropped");
        assert!(
            driven.abandoned,
            "bytes crossed, so the spill is flagged dead"
        );
    }

    #[test]
    fn a_payload_past_the_size_cap_is_dropped_not_buffered() {
        // A hostile oversized payload: build it cheaply by repeating a 3-byte
        // group (4 base64 chars) past the cap.
        let over = (MAX_DATA_IMAGE_BYTES as usize / 3) + 10;
        let mut html = String::from("<p>a</p><img src=\"data:image/png;base64,");
        for _ in 0..over {
            html.push_str("QUJD"); // "ABC"
        }
        html.push_str("\"/><p>b</p>");
        let driven = drive(&html, 4096);
        assert_eq!(driven.blocks, std::vec![blk("p", "a"), blk("p", "b")]);
        assert!(driven.pending.is_empty(), "the oversized image is dropped");
        assert!(driven.abandoned);
        assert!(
            driven.data.len() <= MAX_DATA_IMAGE_BYTES as usize,
            "nothing past the cap crosses"
        );
    }

    #[test]
    fn a_data_image_at_the_document_end_completes_through_finish() {
        let payload = [8u8; 200];
        // No trailing markup: the tag's `>` is the last input byte, and the
        // completion lands inside `finish`'s re-entrant flush.
        let html = std::format!(
            "<p>end</p><img src=\"data:image/png;base64,{}\"/>",
            base64(&payload)
        );
        let driven = drive(&html, usize::MAX);
        assert_eq!(driven.data, payload);
        assert_eq!(driven.pending.len(), 1);
        assert_eq!(driven.blocks, std::vec![blk("p", "end")]);
    }

    #[test]
    fn a_truncated_data_payload_is_abandoned_at_finish() {
        // The document ends mid-payload (no closing quote): drop it.
        let good = base64(&[6u8; 3 * DATA_BUF]);
        let html = std::format!("<p>a</p><img src=\"data:image/png;base64,{good}");
        let driven = drive(&html, usize::MAX);
        assert_eq!(driven.blocks, std::vec![blk("p", "a")]);
        assert!(driven.pending.is_empty());
        assert!(driven.abandoned, "handed-over bytes are flagged dead");
    }

    #[test]
    fn a_data_image_inside_a_skip_region_is_dropped_with_the_region() {
        let html = std::format!(
            "<head><img src=\"data:image/png;base64,{}\"/></head><p>body</p>",
            base64(&[4u8; 30])
        );
        let driven = drive(&html, usize::MAX);
        assert_eq!(driven.blocks, std::vec![blk("p", "body")]);
        assert!(driven.pending.is_empty(), "skipped regions embed nothing");
        assert!(driven.data.is_empty());
    }
}
