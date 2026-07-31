//! The document model the reader pages over — the content IR.
//!
//! A book is a *stream of blocks* (paragraphs, headings, images…) of styled
//! inline *runs*, read one block at a time from storage so a large book never
//! sits in RAM. Parsing is per-format ([`Document`](crate::doc::Document)
//! implementors — [`TextDocument`](crate::doc::text::TextDocument) for a `.txt`,
//! [`MarkdownDocument`](crate::doc::markdown::MarkdownDocument) for a `.md`, and
//! [`StructuredDocument`](crate::doc::structured::StructuredDocument) for an
//! EPUB's block cache); the paginator and reader only see this IR.
//!
//! Memory discipline drives the shape: the IR **borrows** — a
//! [`Run`](crate::doc::Run)'s text is a `&str` into the caller's read buffer,
//! never an owned `String` — and the per-block collections are fixed-capacity
//! [`heapless::Vec`], so streaming and wrapping a page allocate nothing. See
//! [`paginate`](crate::doc::paginate).

pub mod markdown;
pub mod paginate;
pub mod structured;
pub mod text;

use ferris_hal::{Storage, StorageError};

/// Most inline runs one block can hold; a block with more is split. A body
/// paragraph is usually one run — several only when styling changes mid-line.
pub const MAX_RUNS: usize = 32;

/// Most inline images one text block can carry (an `<img>` that flows inside a
/// paragraph rather than breaking it — an equation on the text baseline). A
/// block that references more forces a `continues` split so the overflow lands
/// in the next record; unlike a run overflow, an inline image is never dropped.
pub const MAX_INLINE_IMAGES: usize = 16;

/// Most columns rendered as a grid. Wider tables use the stacked cell stream,
/// which preserves every cell without making a column too narrow to read.
pub const MAX_TABLE_COLUMNS: usize = 8;

/// Metadata for consecutive block reads buffered in a caller-owned scratch
/// slice. The bytes stay in the paginator's existing allocation; documents
/// only record which logical offset they start at and how many are valid.
#[derive(Default)]
pub struct RecordWindow {
    start: u64,
    len: usize,
}

impl RecordWindow {
    pub(crate) fn clear(&mut self) {
        self.len = 0;
    }

    pub(crate) fn replace(&mut self, start: u64, len: usize) {
        self.start = start;
        self.len = len;
    }

    pub(crate) fn bytes_from<'a>(&self, at: u64, buf: &'a [u8]) -> Option<&'a [u8]> {
        let offset = usize::try_from(at.checked_sub(self.start)?).ok()?;
        buf.get(offset..self.len)
    }
}

/// A stream of positioned blocks. Formats implement this; everything above it
/// (paginator, reader) is format-agnostic.
pub trait Document {
    /// Read the block starting at byte offset `at` into `buf`, returning it
    /// (borrowing `buf`) plus streaming metadata. `None` at end of document.
    /// `at` is 0 or a boundary a previous call returned.
    fn block_at<'b>(
        &mut self,
        at: u64,
        storage: &mut dyn Storage,
        buf: &'b mut [u8],
    ) -> Result<Option<Read<'b>>, DocError>;

    /// Read a block while retaining consecutive records already present in
    /// `buf`. Stateless formats keep the default; structured caches override
    /// it so a page pays for storage windows rather than blocks.
    fn block_at_windowed<'b>(
        &mut self,
        at: u64,
        storage: &mut dyn Storage,
        buf: &'b mut [u8],
        window: &mut RecordWindow,
    ) -> Result<Option<Read<'b>>, DocError> {
        window.clear();
        self.block_at(at, storage, buf)
    }

    /// A position from which a forward walk through readable content is
    /// guaranteed to reach `at` — where the paginator starts when it rebuilds
    /// page history for the page at `at`. The default (`0`, the start of the
    /// document) is right for a document that is cheap to replay; a document
    /// may return a *later* origin to bound the replay (the caller re-lays
    /// every page from the origin synchronously) or to stop at an unreadable
    /// gap (a section cache decoding out of order). History built from a
    /// bounded origin is partial: paging back past it leaves the history empty
    /// again, and the next rebuild walks from further up.
    fn walk_origin(&mut self, _at: u64, _storage: &mut dyn Storage) -> u64 {
        0
    }
}

/// One block read from a [`Document`]: the block plus where reading continues.
pub struct Read<'a> {
    pub block: Block<'a>,
    /// Byte offset where the next block starts.
    pub next: u64,
    /// Canonical position where this block starts when it must begin a fresh
    /// page. `None` for ordinary flowing blocks.
    pub page_break_before: Option<u64>,
    /// Whether this block ends its paragraph (a blank line separates it from the
    /// next block). `false` means the next block continues the same paragraph —
    /// a long paragraph split at a read boundary — so no blank line between
    /// them. Computed forward, so streaming never has to read backwards.
    pub ends_paragraph: bool,
}

/// A resumable reading cursor: which block, and how far into it a page begins.
/// `within` is a byte offset into the block's text at a line boundary (0 at the
/// block's start); it is only non-zero when a page starts inside a block that
/// spilled over from the previous page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    pub block: u64,
    pub within: u32,
}

/// Why reading a block failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocError {
    Storage(StorageError),
}

impl From<StorageError> for DocError {
    fn from(e: StorageError) -> Self {
        DocError::Storage(e)
    }
}

/// One structural unit of a book, borrowed from a read buffer.
///
/// Text-bearing variants share [`Text`]; use [`Block::text`] to reach the runs
/// without matching every variant. `Image`/`Rule` carry no text.
pub enum Block<'a> {
    Paragraph(Text<'a>),
    /// Preformatted text: source whitespace is retained and lines render in the
    /// built-in monospace face.
    Pre(Text<'a>),
    Heading {
        level: u8,
        text: Text<'a>,
    },
    ListItem {
        /// `None` for a later cache record continuing one oversized item.
        marker: Option<ListMarker>,
        depth: u8,
        text: Text<'a>,
    },
    Quote {
        depth: u8,
        text: Text<'a>,
    },
    /// A centered table caption.
    Caption(Text<'a>),
    /// One bounded row of a table grid. Oversized and overly wide rows are
    /// represented as [`TableCell`] blocks instead.
    ///
    /// [`TableCell`]: Block::TableCell
    TableRow(TableRow<'a>),
    /// One full-width cell in a table's stacked fallback. `last` marks the
    /// final record when a giant cell spans several bounded cache records.
    TableCell {
        text: Text<'a>,
        last: bool,
    },
    /// Zero-height boundary after a table, used to restore normal paragraph
    /// spacing without requiring the streaming decoder to retain its last row.
    TableEnd,
    /// Zero-height boundary after an outer list, restoring paragraph spacing.
    ListEnd,
    Image(ImageRef),
    Rule,
    // Reserved for later stages: Math.
}

impl<'a> Block<'a> {
    /// The flowing text of this block, if it has any.
    #[must_use]
    pub fn text(&self) -> Option<&Text<'a>> {
        match self {
            Block::Paragraph(t)
            | Block::Pre(t)
            | Block::Heading { text: t, .. }
            | Block::ListItem { text: t, .. }
            | Block::Quote { text: t, .. }
            | Block::Caption(t)
            | Block::TableCell { text: t, .. } => Some(t),
            Block::TableRow(_)
            | Block::TableEnd
            | Block::ListEnd
            | Block::Image(_)
            | Block::Rule => None,
        }
    }
}

/// One borrowed table row. Column width units are sampled once by the XHTML
/// pass and repeated in each independent row record, so a saved page can begin
/// in the middle of a table without replaying earlier records.
pub struct TableRow<'a> {
    pub columns: u8,
    pub widths: [u16; MAX_TABLE_COLUMNS],
    pub cells: heapless::Vec<TableCell<'a>, MAX_TABLE_COLUMNS>,
}

/// One borrowed cell in a grid row.
#[derive(Clone, Copy)]
pub struct TableCell<'a> {
    pub text: &'a str,
    pub colspan: u8,
    pub header: bool,
}

/// Shared flowing text: a sequence of styled runs, plus any images that flow
/// *inside* the text (inline equations and symbols). (Paragraph continuation is
/// carried by [`Read::ends_paragraph`], not here, so it can be computed while
/// streaming forward.)
///
/// Each inline image is anchored at a byte offset into the concatenated run
/// text where an invisible [`OBJECT_REPLACEMENT`] sentinel sits — a zero-width,
/// no-draw character (see [`crate::doc::paginate`]). The paginator flows the
/// runs as usual and places each image at its anchor; a runs-only consumer sees
/// only the invisible sentinel. Kept in a **separate** bounded vector, never
/// woven into `runs`, so a run overflow (which merges and drops style) can never
/// drop an image.
pub struct Text<'a> {
    pub runs: heapless::Vec<Run<'a>, MAX_RUNS>,
    /// Inline images anchored by byte offset into the run text, in ascending
    /// order. Empty for the overwhelming majority of blocks.
    pub inline_images: heapless::Vec<InlineImage, MAX_INLINE_IMAGES>,
}

impl<'a> Text<'a> {
    /// A single unstyled run — the common case (plain body text).
    #[must_use]
    pub fn plain(text: &'a str) -> Self {
        let mut runs = heapless::Vec::new();
        // Capacity is MAX_RUNS >= 1, so pushing one run cannot fail.
        let _ = runs.push(Run {
            style: InlineStyle::PLAIN,
            text,
        });
        Self {
            runs,
            inline_images: heapless::Vec::new(),
        }
    }

    /// The inline images anchored in this text, in ascending byte order.
    #[must_use]
    pub fn inline_images(&self) -> &[InlineImage] {
        &self.inline_images
    }
}

/// A styled span of text. A block's text is a sequence of these.
pub struct Run<'a> {
    pub style: InlineStyle,
    pub text: &'a str,
}

/// Inline styling as flags, so bold+italic combine; the renderer degrades a
/// combination it can't show to the nearest font it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InlineStyle(u8);

impl InlineStyle {
    pub const PLAIN: Self = Self(0);
    pub const BOLD: Self = Self(1 << 0);
    pub const ITALIC: Self = Self(1 << 1);
    pub const CODE: Self = Self(1 << 2);

    /// The union of the three known flags — the mask [`from_bits`] applies so an
    /// unknown bit in a cache byte can never smuggle in a phantom style.
    ///
    /// [`from_bits`]: Self::from_bits
    const KNOWN: u8 = Self::BOLD.0 | Self::ITALIC.0 | Self::CODE.0;

    #[must_use]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    pub const fn has(self, flag: Self) -> bool {
        self.0 & flag.0 != 0
    }

    /// The raw flag bits, for serialising a run's style into the block cache.
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Rebuild a style from cache bytes, ignoring any bit outside the known
    /// flags (forward compatibility / corruption safety).
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits & Self::KNOWN)
    }

    /// The face this inline span uses within a prose line.
    #[must_use]
    pub(crate) const fn font(self, prose: crate::typography::Font) -> crate::typography::Font {
        if self.has(Self::CODE) {
            crate::typography::Font::ReadingCode
        } else {
            prose
        }
    }

    #[must_use]
    pub(crate) const fn weight(self) -> crate::typography::Weight {
        if self.has(Self::BOLD) {
            crate::typography::Weight::Bold
        } else {
            crate::typography::Weight::Regular
        }
    }

    #[must_use]
    pub(crate) const fn slant(self) -> crate::typography::Slant {
        if self.has(Self::ITALIC) {
            crate::typography::Slant::Italic
        } else {
            crate::typography::Slant::Regular
        }
    }
}

/// An inline-style boundary: `style` applies from byte offset `at` onward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StyleMark {
    pub at: u32,
    pub style: InlineStyle,
}

/// A list item's leading marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListMarker {
    Bullet,
    Ordinal(i32),
}

/// A book-image cache id. The high bit records whether an `alt` sidecar may
/// exist; the remaining bits identify the source image.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ImageId(u32);

impl core::fmt::Debug for ImageId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.fmt(f)
    }
}

impl ImageId {
    const ALT_BIT: u32 = 1 << 31;

    pub const NONE: Self = Self(0);

    #[must_use]
    pub const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    #[must_use]
    pub const fn raw(self) -> u32 {
        self.0
    }

    #[must_use]
    pub const fn from_le_bytes(bytes: [u8; 4]) -> Self {
        Self(u32::from_le_bytes(bytes))
    }

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; 4] {
        self.0.to_le_bytes()
    }

    #[must_use]
    pub(crate) const fn source_hash(raw: u32) -> u32 {
        raw & !Self::ALT_BIT
    }

    #[must_use]
    pub(crate) const fn from_source(source: u32, has_alt: bool) -> Self {
        Self(Self::source_hash(source) | if has_alt { Self::ALT_BIT } else { 0 })
    }

    #[must_use]
    pub(crate) const fn source(self) -> u32 {
        Self::source_hash(self.0)
    }

    #[must_use]
    pub(crate) const fn has_alt(self) -> bool {
        self.0 & Self::ALT_BIT != 0
    }
}

/// A reference to a pre-rendered 1-bit image in the book cache; the pixels live
/// in a separate file, the IR carries only the reference and its layout size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageRef {
    pub id: ImageId,
    pub width: u16,
    pub height: u16,
}

/// An image that flows *inside* a text block, anchored at a byte offset into the
/// block's concatenated run text (where an [`OBJECT_REPLACEMENT`] sentinel
/// sits). Carries no lifetime — [`ImageRef`] is `Copy` — so it never extends the
/// read-buffer borrow the runs hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InlineImage {
    /// Byte offset of the sentinel in the block's run text.
    pub at: u32,
    pub image: ImageRef,
}

/// The Unicode OBJECT REPLACEMENT CHARACTER (U+FFFC), used as the placeholder a
/// [`InlineImage`] anchors to. It carries no glyph in the reading faces, so it
/// measures zero width and paints nothing (see
/// [`crate::typography::char_width`]) — the image is drawn separately at the
/// anchor. Three bytes in UTF-8, giving the image a real span so a page break
/// can resume immediately after it.
pub const OBJECT_REPLACEMENT: char = '\u{FFFC}';

impl core::fmt::Display for Position {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}.{}", self.block, self.within)
    }
}

impl core::str::FromStr for Position {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (block, within) = text
            .split_once('.')
            .ok_or("position must be block.within")?;
        Ok(Self {
            block: block.parse().map_err(|_| "block must be a number")?,
            within: within.parse().map_err(|_| "within must be a number")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;

    use super::*;

    #[test]
    fn positions_order_by_block_then_within() {
        let start = Position::default();
        let section_zero = Position {
            block: structured::section_position(0, 1),
            within: 0,
        };
        let section_zero_within = Position {
            within: 1,
            ..section_zero
        };
        let section_one = Position {
            block: structured::section_position(1, 0),
            within: 0,
        };

        assert!(start < section_zero);
        assert!(section_zero < section_zero_within);
        assert!(section_zero_within < section_one);
    }

    #[test]
    fn position_text_round_trips_and_rejects_malformed_input() {
        let position = Position {
            block: 9_223_372_127_049_092_105,
            within: 37,
        };

        assert_eq!(position.to_string(), "9223372127049092105.37");
        assert_eq!(position.to_string().parse(), Ok(position));
        assert_eq!(
            "42".parse::<Position>(),
            Err("position must be block.within")
        );
        assert_eq!("block.0".parse::<Position>(), Err("block must be a number"));
        assert_eq!(
            "42.within".parse::<Position>(),
            Err("within must be a number")
        );
    }

    #[test]
    fn block_text_reaches_runs_of_text_blocks_only() {
        let para = Block::Paragraph(Text::plain("hi"));
        assert_eq!(para.text().map(|t| t.runs[0].text), Some("hi"));

        let heading = Block::Heading {
            level: 2,
            text: Text::plain("Title"),
        };
        assert_eq!(heading.text().map(|t| t.runs[0].text), Some("Title"));

        // Structural, text-free variants have no runs.
        assert!(Block::Rule.text().is_none());
        assert!(Block::Image(ImageRef {
            id: ImageId::from_raw(1),
            width: 10,
            height: 10,
        })
        .text()
        .is_none());
    }

    #[test]
    fn inline_style_flags_combine_and_test() {
        let bi = InlineStyle::BOLD.with(InlineStyle::ITALIC);
        assert!(bi.has(InlineStyle::BOLD));
        assert!(bi.has(InlineStyle::ITALIC));
        assert!(!bi.has(InlineStyle::CODE));
        assert!(!InlineStyle::PLAIN.has(InlineStyle::BOLD));
        assert_eq!(
            InlineStyle::CODE.font(crate::typography::Font::Body),
            crate::typography::Font::ReadingCode
        );
    }

    #[test]
    fn named_ir_records_cost_no_more_than_their_old_tuples() {
        assert_eq!(
            core::mem::size_of::<StyleMark>(),
            core::mem::size_of::<(u32, InlineStyle)>()
        );
        assert_eq!(
            core::mem::size_of::<ImageRef>(),
            core::mem::size_of::<(u32, u16, u16)>()
        );
        assert_eq!(core::mem::size_of::<ImageId>(), core::mem::size_of::<u32>());
    }

    #[test]
    fn image_id_preserves_tagged_wire_bits() {
        let plain = ImageId::from_source(0xDEAD_BEEF, false);
        let tagged = ImageId::from_source(0xDEAD_BEEF, true);

        assert_eq!(plain.raw(), 0x5EAD_BEEF);
        assert_eq!(tagged.raw(), 0xDEAD_BEEF);
        assert_eq!(plain.source(), tagged.source());
        assert!(!plain.has_alt());
        assert!(tagged.has_alt());
        assert_eq!(ImageId::from_le_bytes(tagged.to_le_bytes()), tagged);
    }
}
