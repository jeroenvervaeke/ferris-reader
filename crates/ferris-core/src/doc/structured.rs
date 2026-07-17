//! A structured block-stream [`Document`]: the cache an EPUB decodes to, and the
//! reader that pages it.
//!
//! A `.txt` carries no structure, so decoding an EPUB through a plain-text cache
//! (as the reader once did) *threw away* everything the [content IR](super)
//! models — a heading became a body paragraph, styling vanished, an image left
//! no trace. This cache keeps the structure instead: it is a flat sequence of
//! self-describing **block records**, one per [`Block`], that the reader decodes
//! straight back into the IR the paginator already lays out.
//!
//! The memory discipline is identical to the text path: [`block_at`] reads one
//! record into the caller's buffer and the returned [`Block`] *borrows* it — no
//! allocation per page, the whole book never in RAM. Records are position
//! independent (no back-references), so the two-pass builder can concatenate
//! sections in any order, and a saved reading position is just the byte offset
//! of a record.
//!
//! Wire format (little-endian), one record:
//!
//! ```text
//! u8  kind      0 Paragraph | 1 Heading | 2 Rule | 3 Image
//! u8  flags     bit0 = continues (this block does NOT end its paragraph)
//! -- kind-specific --
//!   Heading: u8 level
//!   Image:   u32 id, u16 width, u16 height
//! -- text payload (Paragraph, Heading only) --
//! u8  run_count
//! run × { u8 style, u16 len, [u8; len] utf8 }
//! ```
//!
//! The record set is deliberately extensible: unknown kinds decode as
//! end-of-document (so a misaligned/corrupt offset degrades safely rather than
//! yielding garbage). The multi-run text payload carries per-run styling — the
//! XHTML pass now emits it (bold/italic/code inline runs; see
//! [`crate::book::epub::xhtml`]) — leaving room for later passes (list markers,
//! decoded images) without a format break.
//!
//! [`block_at`]: Document::block_at

use alloc::collections::TryReserveError;
use alloc::string::String;
use alloc::vec::Vec;

use ferris_hal::Storage;

use super::{Block, DocError, Document, ImageRef, InlineStyle, Read, Run, Text, MAX_RUNS};

/// Largest text payload a single record carries. Sized so a whole record stays
/// within the pager's per-block read buffer; the builder splits a longer block
/// into `continues`-flagged records, so this also bounds the builder's live
/// per-block memory during decode.
pub const MAX_BLOCK_TEXT: usize = 4096;

/// A book stored as a stream of block records (the EPUB block cache). Stateless
/// and seek-based, exactly like [`super::text::TextDocument`]: a byte offset
/// names a record, and reading re-opens the file through [`Storage`].
pub struct StructuredDocument {
    path: String,
}

impl StructuredDocument {
    #[must_use]
    pub fn new(path: String) -> Self {
        Self { path }
    }
}

/// Append a paragraph record. `continues` is set when this record is the
/// non-final piece of a block too long for one record (its text flows into the
/// next), so the reader draws no paragraph break between them.
///
/// `marks` are inline-style boundaries over `text`: each `(offset, style)` means
/// "from this byte offset onward the run style is `style`", so the payload is
/// written as one run per span (see [`write_text_block`]). Pass `&[]` for
/// uniformly plain text.
pub fn write_paragraph(
    out: &mut Vec<u8>,
    text: &str,
    marks: &[(u32, InlineStyle)],
    continues: bool,
) -> Result<(), TryReserveError> {
    write_text_block(out, KIND_PARAGRAPH, 0, text, marks, continues)
}

/// Append a heading record at `level` (1–6, as in `<h1>`…`<h6>`). `marks` carry
/// inline styling exactly as for [`write_paragraph`].
pub fn write_heading(
    out: &mut Vec<u8>,
    level: u8,
    text: &str,
    marks: &[(u32, InlineStyle)],
    continues: bool,
) -> Result<(), TryReserveError> {
    write_text_block(out, KIND_HEADING, level, text, marks, continues)
}

/// Append a horizontal-rule record (no text, never a continuation).
pub fn write_rule(out: &mut Vec<u8>) -> Result<(), TryReserveError> {
    out.try_reserve(2)?;
    out.push(KIND_RULE);
    out.push(0);
    Ok(())
}

/// Append an image record: the cache id of its pixel file and its stored
/// dimensions (what the paginator lays out against).
pub fn write_image(out: &mut Vec<u8>, image: ImageRef) -> Result<(), TryReserveError> {
    out.try_reserve(2 + 8)?;
    out.push(KIND_IMAGE);
    out.push(0);
    out.extend_from_slice(&image.id.to_le_bytes());
    out.extend_from_slice(&image.width.to_le_bytes());
    out.extend_from_slice(&image.height.to_le_bytes());
    Ok(())
}

impl Document for StructuredDocument {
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
        // A record fits within `MAX_BLOCK_TEXT` + a few header bytes, well under
        // the read buffer, so one read always holds a whole record. A record
        // that does not parse (a stale offset into an older cache, a corrupt
        // card) is treated as end-of-document rather than decoded into garbage.
        let Some(record) = buf.get(..n) else {
            return Ok(None);
        };
        let Some((block, len, continues)) = decode_block(record) else {
            return Ok(None);
        };
        Ok(Some(Read {
            block,
            next: at + len as u64,
            ends_paragraph: !continues,
        }))
    }
}

/// A book stored as **one file per spine section** (the incremental EPUB cache
/// under `<CACHE_DIR>/<key>/N.fbk`), paged as a single continuous document.
///
/// A page position is a global byte offset over the concatenation of the
/// completed section files, mapped internally to `(section, local offset)` — so
/// [`Position`](super::Position) stays an opaque `u64` and the paginator needs no
/// changes. As a background build finishes more sections, `block_at` at the
/// decoded edge re-reads the completion marker and extends its section table, so
/// the document reveals new content with no back-channel from the reader.
pub struct SectionedDocument {
    /// Directory of the per-section files (`<CACHE_DIR>/<key>`).
    dir: String,
    /// The completion marker recording how many sections are decoded.
    marker: String,
    /// Fully-decoded sections known so far.
    complete: usize,
    /// `starts[s]` is the global offset where section `s` begins; length is
    /// `complete + 1`, so `starts[complete]` is where the *in-flight* section
    /// (the one currently decoding) begins.
    starts: Vec<u64>,
    /// Current byte length of the in-flight section `complete`'s file — the
    /// background build appends to it, so its content is pageable *as it grows*,
    /// not only once the section finishes. `0` when there is no in-flight section
    /// (all decoded) or it has not been written yet.
    frontier_len: u64,
}

impl SectionedDocument {
    #[must_use]
    pub fn new(dir: String, marker: String, storage: &mut dyn Storage) -> Self {
        let mut doc = Self {
            dir,
            marker,
            complete: 0,
            starts: alloc::vec![0u64],
            frontier_len: 0,
        };
        doc.extend(storage);
        doc
    }

    /// Global offset just past the last readable byte — the end of the completed
    /// sections plus however much of the in-flight section has been written.
    fn readable_end(&self) -> u64 {
        // `starts` always holds `complete + 1` entries, so index `complete` exists.
        self.starts.get(self.complete).copied().unwrap_or(0) + self.frontier_len
    }

    /// Re-read the marker: append each newly-completed section's final length to
    /// `starts`, then refresh the in-flight section's current length. A growth
    /// allocation failure just stops early (extra sections stay hidden until the
    /// next call).
    fn extend(&mut self, storage: &mut dyn Storage) {
        let target = crate::book::cached_section_count(&self.marker, storage);
        while self.complete < target {
            if self.starts.try_reserve(1).is_err() {
                break;
            }
            let path = crate::book::section_file(&self.dir, self.complete);
            let len = storage.len(&path).unwrap_or(0);
            // `starts` currently ends at index `complete` (its last element).
            let base = self.starts.get(self.complete).copied().unwrap_or(0);
            self.starts.push(base + len);
            self.complete += 1;
        }
        // The section after the last completed one is the decode frontier; its
        // file grows as the build appends. `len` fails (→ 0) if it does not exist
        // yet, or if the whole book is decoded (there is no next section).
        let frontier = crate::book::section_file(&self.dir, self.complete);
        self.frontier_len = storage.len(&frontier).unwrap_or(0);
    }

    /// The completed-section index owning global offset `at`
    /// (`at < starts[complete]`).
    fn section_of(&self, at: u64) -> usize {
        // Number of section starts at or before `at`, minus one. An empty
        // section (`starts[s] == starts[s+1]`) is skipped to the next non-empty
        // one, which is correct — it has no bytes at that offset.
        self.starts.partition_point(|&start| start <= at).max(1) - 1
    }
}

impl Document for SectionedDocument {
    fn block_at<'b>(
        &mut self,
        at: u64,
        storage: &mut dyn Storage,
        buf: &'b mut [u8],
    ) -> Result<Option<Read<'b>>, DocError> {
        if at >= self.readable_end() {
            // At the decoded edge: the background build may have written more.
            self.extend(storage);
            if at >= self.readable_end() {
                return Ok(None); // truly the end of decoded content
            }
        }
        // A completed section, or the in-flight frontier section (`complete`).
        // `starts` always holds `complete + 1` entries and `section_of` returns an
        // index in `0..=complete`, so both lookups are in range.
        let frontier_start = self.starts.get(self.complete).copied().unwrap_or(0);
        let section = if at < frontier_start {
            self.section_of(at)
        } else {
            self.complete
        };
        let local = at - self.starts.get(section).copied().unwrap_or(0);
        let path = crate::book::section_file(&self.dir, section);
        let n = storage.read_at(&path, local, buf)?;
        if n == 0 {
            return Ok(None);
        }
        let Some(record) = buf.get(..n) else {
            return Ok(None);
        };
        let Some((block, len, continues)) = decode_block(record) else {
            return Ok(None);
        };
        Ok(Some(Read {
            block,
            next: at + len as u64,
            ends_paragraph: !continues,
        }))
    }
}

// Record kinds (the leading byte of every record).
const KIND_PARAGRAPH: u8 = 0;
const KIND_HEADING: u8 = 1;
const KIND_RULE: u8 = 2;
/// A pre-rendered image: `u32` pixel-file id plus stored width/height (see
/// [`write_image`]; the pixels live in the cache's `.fim` files).
const KIND_IMAGE: u8 = 3;

/// `flags` bit 0: this record does not end its paragraph — the next record
/// continues the same block (a block split because its text outran one record).
const FLAG_CONTINUES: u8 = 1 << 0;

fn write_text_block(
    out: &mut Vec<u8>,
    kind: u8,
    level: u8,
    text: &str,
    marks: &[(u32, InlineStyle)],
    continues: bool,
) -> Result<(), TryReserveError> {
    debug_assert!(text.len() <= MAX_BLOCK_TEXT, "record text exceeds the cap");
    let runs = run_bounds(text, marks);
    let has_level = kind == KIND_HEADING;
    let payload: usize = runs
        .iter()
        .map(|&(start, end, _)| 1 + 2 + (end - start))
        .sum();
    let need = 2 + usize::from(has_level) + 1 + payload;
    out.try_reserve(need)?;
    out.push(kind);
    out.push(if continues { FLAG_CONTINUES } else { 0 });
    if has_level {
        out.push(level);
    }
    out.push(runs.len() as u8);
    for &(start, end, style) in &runs {
        out.push(style.bits());
        out.extend_from_slice(&((end - start) as u16).to_le_bytes());
        // `run_bounds` yields offsets within `text`, so this range is always valid.
        out.extend_from_slice(text.as_bytes().get(start..end).unwrap_or(&[]));
    }
    Ok(())
}

/// Turn inline-style `marks` into concrete run boundaries `(start, end, style)`
/// covering all of `text`. Any prefix before the first mark is [`PLAIN`], and
/// the runs are clamped to [`MAX_RUNS`] by merging the overflow into the last one
/// — a bound that only bites on pathological markup (>32 style changes inside one
/// 4 KB record), where losing fine styling on the tail is the graceful failure.
///
/// [`PLAIN`]: InlineStyle::PLAIN
fn run_bounds(
    text: &str,
    marks: &[(u32, InlineStyle)],
) -> heapless::Vec<(usize, usize, InlineStyle), MAX_RUNS> {
    let mut runs: heapless::Vec<(usize, usize, InlineStyle), MAX_RUNS> = heapless::Vec::new();
    let len = text.len();
    let mut push = |start: usize, end: usize, style: InlineStyle| {
        if start >= end {
            return;
        }
        // Full: extend the last run to keep coverage contiguous, dropping the
        // overflowing run's own style (see the doc comment).
        if let (true, Some(last)) = (runs.is_full(), runs.last_mut()) {
            last.1 = end;
        } else {
            let _ = runs.push((start, end, style));
        }
    };

    let mut start = 0usize;
    let mut style = InlineStyle::PLAIN;
    for &(at, next_style) in marks {
        let at = (at as usize).min(len);
        push(start, at, style);
        start = at;
        style = next_style;
    }
    push(start, len, style);
    // An empty block still writes one (empty) PLAIN run so `run_count` is never 0.
    if runs.is_empty() {
        let _ = runs.push((0, 0, InlineStyle::PLAIN));
    }
    runs
}

/// Decode the record at the front of `buf`: the block (borrowing `buf`), the
/// record's byte length, and its `continues` flag. `None` on an unknown kind or
/// a payload that runs past `buf` (truncated read / stale offset / corruption).
fn decode_block(buf: &[u8]) -> Option<(Block<'_>, usize, bool)> {
    let kind = *buf.first()?;
    let continues = *buf.get(1)? & FLAG_CONTINUES != 0;
    let mut pos = 2;
    let block = match kind {
        KIND_PARAGRAPH => {
            let (text, next) = decode_text(buf, pos)?;
            pos = next;
            Block::Paragraph(text)
        }
        KIND_HEADING => {
            let level = *buf.get(pos)?;
            pos += 1;
            let (text, next) = decode_text(buf, pos)?;
            pos = next;
            Block::Heading { level, text }
        }
        KIND_RULE => Block::Rule,
        KIND_IMAGE => {
            let id = u32_le(buf, pos)?;
            let width = u16_le(buf, pos + 4)?;
            let height = u16_le(buf, pos + 6)?;
            pos += 8;
            Block::Image(ImageRef { id, width, height })
        }
        _ => return None,
    };
    Some((block, pos, continues))
}

/// Decode a text payload (`run_count` then that many runs) starting at `pos`,
/// returning the [`Text`] and the offset just past it.
fn decode_text(buf: &[u8], mut pos: usize) -> Option<(Text<'_>, usize)> {
    let run_count = *buf.get(pos)? as usize;
    pos += 1;
    if run_count > MAX_RUNS {
        return None; // more runs than a block can hold: corrupt
    }
    let mut runs = heapless::Vec::new();
    for _ in 0..run_count {
        let style = InlineStyle::from_bits(*buf.get(pos)?);
        pos += 1;
        let len = u16_le(buf, pos)? as usize;
        pos += 2;
        let bytes = buf.get(pos..pos + len)?;
        pos += len;
        let text = core::str::from_utf8(bytes).ok()?;
        // `run_count <= MAX_RUNS` (checked above) is exactly the Vec's capacity.
        runs.push(Run { style, text }).ok()?;
    }
    Some((Text { runs }, pos))
}

fn u16_le(b: &[u8], i: usize) -> Option<u16> {
    match b.get(i..i + 2) {
        Some(&[lo, hi]) => Some(u16::from_le_bytes([lo, hi])),
        _ => None,
    }
}

fn u32_le(b: &[u8], i: usize) -> Option<u32> {
    match b.get(i..i + 4) {
        Some(&[b0, b1, b2, b3]) => Some(u32::from_le_bytes([b0, b1, b2, b3])),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::ToString;
    use std::vec::Vec;

    use super::*;
    use crate::test_support::MemStorage;

    /// A decoded block flattened to `(kind, text, ends_paragraph)` for asserting.
    #[derive(Debug, PartialEq, Eq)]
    struct Decoded {
        kind: &'static str,
        text: std::string::String,
        ends_paragraph: bool,
    }

    /// Read every record of a cache built from `bytes`, from offset 0.
    fn decode_all(bytes: &[u8]) -> Vec<Decoded> {
        let mut storage = MemStorage::default();
        storage.seed("/c.fbk", bytes);
        let mut doc = StructuredDocument::new("/c.fbk".to_string());
        let mut out = Vec::new();
        let mut at = 0u64;
        let mut buf = std::vec![0u8; 8192];
        while let Some(read) = doc.block_at(at, &mut storage, &mut buf).unwrap() {
            let (kind, text) = match &read.block {
                Block::Paragraph(t) => ("p", t.runs.iter().map(|r| r.text).collect()),
                Block::Heading { level, text } => (
                    heading_kind(*level),
                    text.runs.iter().map(|r| r.text).collect(),
                ),
                Block::Rule => ("rule", std::string::String::new()),
                Block::Image(_) => ("image", std::string::String::new()),
                _ => ("other", std::string::String::new()),
            };
            out.push(Decoded {
                kind,
                text,
                ends_paragraph: read.ends_paragraph,
            });
            assert!(read.next > at, "must make progress");
            at = read.next;
        }
        out
    }

    fn heading_kind(level: u8) -> &'static str {
        match level {
            1 => "h1",
            2 => "h2",
            _ => "h",
        }
    }

    #[test]
    fn roundtrips_paragraph_heading_and_rule_in_order() {
        let mut out = Vec::new();
        write_heading(&mut out, 1, "Chapter One", &[], false).unwrap();
        write_paragraph(&mut out, "First body.", &[], false).unwrap();
        write_rule(&mut out).unwrap();
        write_paragraph(&mut out, "After the rule.", &[], false).unwrap();

        let got = decode_all(&out);
        assert_eq!(
            got,
            std::vec![
                Decoded {
                    kind: "h1",
                    text: "Chapter One".into(),
                    ends_paragraph: true
                },
                Decoded {
                    kind: "p",
                    text: "First body.".into(),
                    ends_paragraph: true
                },
                Decoded {
                    kind: "rule",
                    text: "".into(),
                    ends_paragraph: true
                },
                Decoded {
                    kind: "p",
                    text: "After the rule.".into(),
                    ends_paragraph: true
                },
            ]
        );
    }

    #[test]
    fn continues_flag_becomes_ends_paragraph_false() {
        let mut out = Vec::new();
        write_paragraph(&mut out, "A long paragraph split", &[], true).unwrap();
        write_paragraph(&mut out, "across two records.", &[], false).unwrap();

        let got = decode_all(&out);
        assert_eq!(got.len(), 2);
        assert!(
            !got[0].ends_paragraph,
            "the split piece does not end the paragraph"
        );
        assert!(got[1].ends_paragraph, "the final piece ends it");
    }

    #[test]
    fn image_record_roundtrips_id_and_dimensions() {
        let mut out = Vec::new();
        write_paragraph(&mut out, "before", &[], false).unwrap();
        write_image(
            &mut out,
            ImageRef {
                id: 0xA1B2_C3D4,
                width: 320,
                height: 200,
            },
        )
        .unwrap();
        write_paragraph(&mut out, "after", &[], false).unwrap();

        let mut storage = MemStorage::default();
        storage.seed("/c.fbk", &out);
        let mut doc = StructuredDocument::new("/c.fbk".to_string());
        let mut buf = std::vec![0u8; 8192];
        let first = doc.block_at(0, &mut storage, &mut buf).unwrap().unwrap();
        let mut buf2 = std::vec![0u8; 8192];
        let second = doc
            .block_at(first.next, &mut storage, &mut buf2)
            .unwrap()
            .unwrap();
        match second.block {
            Block::Image(image) => {
                assert_eq!(image.id, 0xA1B2_C3D4);
                assert_eq!((image.width, image.height), (320, 200));
            }
            _ => panic!("expected an image block"),
        }
        assert!(second.ends_paragraph);
        // And the stream continues past it.
        let mut buf3 = std::vec![0u8; 8192];
        let third = doc
            .block_at(second.next, &mut storage, &mut buf3)
            .unwrap()
            .unwrap();
        assert_eq!(
            third.block.text().map(|t| t.runs[0].text),
            Some("after"),
            "decoding resumes after the image record"
        );
    }

    #[test]
    fn heading_level_is_preserved() {
        let mut out = Vec::new();
        write_heading(&mut out, 2, "Subsection", &[], false).unwrap();
        assert_eq!(decode_all(&out)[0].kind, "h2");
    }

    #[test]
    fn an_unknown_kind_byte_reads_as_end_of_document() {
        // A stale offset from an older cache format, or a corrupt card, must not
        // decode into a garbage block — it ends the document instead, which the
        // pager's resume guard turns into a restart.
        let bytes = std::vec![0xFEu8, 0x00, 0x11, 0x22];
        assert!(decode_all(&bytes).is_empty());
    }

    #[test]
    fn a_truncated_record_reads_as_end_of_document() {
        // A record header claiming a longer payload than the bytes present.
        let mut out = Vec::new();
        write_paragraph(&mut out, "hello", &[], false).unwrap();
        out.truncate(out.len() - 2); // chop the tail of the run text
        assert!(decode_all(&out).is_empty());
    }

    #[test]
    fn decodes_a_hand_written_multi_run_block() {
        // A two-run styled paragraph must decode both runs — the round trip the
        // decoder performs for every styled block the XHTML pass now emits.
        let mut out = Vec::new();
        out.push(KIND_PARAGRAPH);
        out.push(0); // flags
        out.push(2); // run_count
        for (style, text) in [(InlineStyle::PLAIN, "plain "), (InlineStyle::BOLD, "bold")] {
            out.push(style.bits());
            out.extend_from_slice(&(text.len() as u16).to_le_bytes());
            out.extend_from_slice(text.as_bytes());
        }

        assert_eq!(
            styled_runs(&out),
            std::vec![
                ("plain ".to_string(), InlineStyle::PLAIN),
                ("bold".to_string(), InlineStyle::BOLD),
            ]
        );
    }

    /// Decode the first block of `bytes` into `(text, style)` runs.
    fn styled_runs(bytes: &[u8]) -> Vec<(std::string::String, InlineStyle)> {
        let mut storage = MemStorage::default();
        storage.seed("/c.fbk", bytes);
        let mut doc = StructuredDocument::new("/c.fbk".to_string());
        let mut buf = std::vec![0u8; 8192];
        let read = doc.block_at(0, &mut storage, &mut buf).unwrap().unwrap();
        let text = read.block.text().expect("a text block");
        text.runs
            .iter()
            .map(|r| (r.text.to_string(), r.style))
            .collect()
    }

    #[test]
    fn write_paragraph_splits_text_into_runs_at_the_marks() {
        // "plain BOLD plain" — marks at the emphasis boundaries.
        let text = "a bold c";
        let marks = [
            (0, InlineStyle::PLAIN),
            (2, InlineStyle::BOLD),
            (6, InlineStyle::PLAIN),
        ];
        let mut out = Vec::new();
        write_paragraph(&mut out, text, &marks, false).unwrap();
        assert_eq!(
            styled_runs(&out),
            std::vec![
                ("a ".to_string(), InlineStyle::PLAIN),
                ("bold".to_string(), InlineStyle::BOLD),
                (" c".to_string(), InlineStyle::PLAIN),
            ]
        );
    }

    #[test]
    fn marks_not_starting_at_zero_get_a_leading_plain_run() {
        let mut out = Vec::new();
        write_paragraph(&mut out, "hi there", &[(3, InlineStyle::ITALIC)], false).unwrap();
        assert_eq!(
            styled_runs(&out),
            std::vec![
                ("hi ".to_string(), InlineStyle::PLAIN),
                ("there".to_string(), InlineStyle::ITALIC),
            ]
        );
    }

    #[test]
    fn no_marks_is_one_plain_run() {
        let mut out = Vec::new();
        write_paragraph(&mut out, "just plain", &[], false).unwrap();
        assert_eq!(
            styled_runs(&out),
            std::vec![("just plain".to_string(), InlineStyle::PLAIN)]
        );
    }

    #[test]
    fn more_style_changes_than_max_runs_merge_into_the_last_run() {
        // One style flip per character far exceeds MAX_RUNS; the record must still
        // be decodable (run_count <= MAX_RUNS) with the overflow merged, not
        // rejected as corrupt.
        let text: std::string::String = "x".repeat(MAX_RUNS * 2);
        let marks: Vec<(u32, InlineStyle)> = (0..text.len())
            .map(|i| {
                let style = if i % 2 == 0 {
                    InlineStyle::BOLD
                } else {
                    InlineStyle::PLAIN
                };
                (i as u32, style)
            })
            .collect();
        let mut out = Vec::new();
        write_paragraph(&mut out, &text, &marks, false).unwrap();
        let runs = styled_runs(&out);
        assert!(
            runs.len() <= MAX_RUNS,
            "run count is clamped: {}",
            runs.len()
        );
        // No text is lost to the clamp: the runs still concatenate to the source.
        let joined: std::string::String = runs.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(joined, text);
    }
}
