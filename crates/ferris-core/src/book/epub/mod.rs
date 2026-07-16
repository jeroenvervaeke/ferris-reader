//! EPUB parsing: from a `.epub` file to the ordered block records of its spine.
//!
//! An EPUB is a ZIP ([`zip`]) of XHTML documents ([`xhtml`]) plus two manifests
//! that say which documents to read and in what order:
//! `META-INF/container.xml` points at the OPF package file, whose `<spine>`
//! lists the content documents in reading order. This module resolves that
//! chain and exposes the spine as a sequence of [`SectionText`] streams.
//!
//! Everything here is parsing, kept apart from rendering: it turns bytes on
//! storage into the structured block records of [`crate::doc::structured`] and
//! nothing more. The reader never sees XHTML or a ZIP — it reads the block cache
//! these streams build (see [`super`]).
//!
//! Memory shapes the design. A picture book's OPF can be tens of KB (hundreds
//! of manifest entries), so the OPF is *streamed* through [`OpfParser`] keeping
//! only content-document entries, never buffered whole; and each section is
//! pumped one bounded block at a time so a 140 KB chapter costs fixed scratch.

mod css;
mod xhtml;
mod zip;

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use ferris_hal::{Storage, StorageError};

use self::css::Emphasis;
use self::xhtml::BlockEmitter;
use self::zip::{Archive, EntryReader, ZipError};

/// A parsed EPUB: its ZIP archive and the resolved reading order as indices
/// into the archive's entry list (never the paths again — those already live in
/// the archive). Cheap to hold — the heavy per-section decode happens only while
/// a [`SectionText`] is alive.
pub struct Epub {
    archive: Archive,
    spine: Vec<usize>,
    /// Book-wide CSS emphasis map (which classes/elements/inline styles render
    /// bold or italic), parsed once from every stylesheet the manifest lists.
    /// Cloned into each section's decoder, which augments it with that section's
    /// in-document `<style>` rules.
    emphasis: Emphasis,
}

/// Why an EPUB could not be opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpubError {
    /// The ZIP container itself is unreadable/unsupported.
    Zip(ZipError),
    /// The EPUB structure is missing or unusable (no container, OPF, or spine).
    Malformed,
    /// The book is too large to decode within the free heap. Surfaced (as a
    /// reader notice) instead of panicking on allocation failure.
    OutOfMemory,
}

impl From<ZipError> for EpubError {
    fn from(e: ZipError) -> Self {
        match e {
            ZipError::OutOfMemory => EpubError::OutOfMemory,
            other => EpubError::Zip(other),
        }
    }
}

impl From<StorageError> for EpubError {
    fn from(e: StorageError) -> Self {
        EpubError::Zip(ZipError::Storage(e))
    }
}

impl Epub {
    /// Open the EPUB at `path`: read the container, stream the OPF, and resolve
    /// the spine to existing content entries.
    pub fn open(path: &str, storage: &mut dyn Storage) -> Result<Self, EpubError> {
        let archive = Archive::open(path, storage)?;

        // The container is tiny; read it whole. It names the OPF file.
        let container = archive.read_small(CONTAINER, SMALL_CAP, storage)?;
        let opf_path = find_opf(&container).ok_or(EpubError::Malformed)?;
        if !archive.has(&opf_path) {
            return Err(EpubError::Malformed);
        }

        // The OPF may be large (image-heavy manifests); stream it.
        let mut parser = OpfParser::new();
        let mut utf8 = Utf8Reassembler::new();
        archive.stream(&opf_path, storage, &mut |bytes| {
            utf8.feed(bytes, &mut |text| parser.push(text));
            true
        })?;
        utf8.finish(&mut |text| parser.push(text));
        if parser.out_of_memory {
            return Err(EpubError::OutOfMemory);
        }
        let (items, idrefs, css_hrefs) = parser.finish();

        let base = parent_dir(&opf_path);
        let mut spine: Vec<usize> = Vec::new();
        for idref in &idrefs {
            if let Some(item) = items.iter().find(|item| item.id == *idref) {
                let name = resolve(base, &item.href);
                if let Some(index) = archive.entry_index(&name) {
                    spine.try_reserve(1).map_err(|_| EpubError::OutOfMemory)?;
                    spine.push(index);
                }
            }
        }
        if spine.is_empty() {
            return Err(EpubError::Malformed);
        }

        // Parse every stylesheet the manifest lists into one book-wide emphasis
        // map. A sheet that is missing, too big, or malformed is skipped (it only
        // costs some class emphasis) — never a reason to fail opening the book.
        let mut emphasis = Emphasis::default();
        for href in css_hrefs.iter().take(MAX_STYLESHEETS) {
            let name = resolve(base, href);
            let Ok(bytes) = archive.read_small(&name, SMALL_CAP, storage) else {
                continue;
            };
            if let Ok(text) = core::str::from_utf8(&bytes) {
                emphasis.parse_into(text);
            }
            if emphasis.out_of_memory() {
                return Err(EpubError::OutOfMemory);
            }
        }

        Ok(Self {
            archive,
            spine,
            emphasis,
        })
    }

    #[cfg(test)]
    pub(crate) fn rule_count(&self) -> usize {
        self.emphasis.rule_count()
    }

    /// Number of spine sections (reading-order documents).
    #[must_use]
    pub fn section_count(&self) -> usize {
        self.spine.len()
    }

    /// Begin streaming section `idx` as block records.
    pub fn section_text(
        &self,
        idx: usize,
        storage: &mut dyn Storage,
    ) -> Result<SectionText, EpubError> {
        let &entry_index = self.spine.get(idx).ok_or(EpubError::Malformed)?;
        let reader = self.archive.open_entry_at(entry_index, storage)?;
        Ok(SectionText {
            reader,
            // Each section decodes against its own copy of the book-wide emphasis
            // map, so its in-document `<style>` rules stay local to it.
            emitter: BlockEmitter::with_css(self.emphasis.clone()),
            utf8: Utf8Reassembler::new(),
            finished: false,
        })
    }
}

/// A section being decoded to block records, one bounded step per [`pump`].
/// Reads only from storage (never writes), so a caller may write the produced
/// records to the *same* storage between pumps — exactly what the cache builder
/// does.
///
/// [`pump`]: SectionText::pump
pub struct SectionText {
    reader: EntryReader,
    emitter: BlockEmitter,
    utf8: Utf8Reassembler,
    finished: bool,
}

impl SectionText {
    /// Decode one step, appending completed block records to `out`. Returns
    /// `Ok(true)` while more of the section remains, `Ok(false)` at its end, and
    /// `Err(OutOfMemory)` if a record could not be allocated.
    pub fn pump(
        &mut self,
        storage: &mut dyn Storage,
        out: &mut Vec<u8>,
    ) -> Result<bool, EpubError> {
        if self.finished {
            return Ok(false);
        }
        // Split the borrow so the sink can touch the other fields while
        // `reader` is borrowed by `pump`.
        let Self {
            reader,
            emitter,
            utf8,
            finished,
        } = self;
        let more = reader.pump(storage, &mut |bytes| {
            utf8.feed(bytes, &mut |text| emitter.push(text, out));
            true
        })?;
        if !more {
            utf8.finish(&mut |text| emitter.push(text, out));
            emitter.finish(out);
            *finished = true;
        }
        if emitter.out_of_memory() {
            return Err(EpubError::OutOfMemory);
        }
        Ok(more)
    }
}

/// Fixed path of the EPUB container manifest.
const CONTAINER: &str = "META-INF/container.xml";
/// Cap for whole-in-memory manifest reads (container/OPF header). The OPF is
/// *streamed*, not read through this, so a huge manifest can't blow it.
const SMALL_CAP: usize = 64 * 1024;

/// Reassembles UTF-8 across arbitrary byte-chunk boundaries: an inflate block
/// can split a multi-byte character, and the downstream text parsers want
/// `&str`. Carries at most a few trailing bytes between feeds.
struct Utf8Reassembler {
    carry: Vec<u8>,
}

impl Utf8Reassembler {
    fn new() -> Self {
        Self { carry: Vec::new() }
    }

    /// Append `bytes`, hand every now-complete `&str` prefix to `emit`, and keep
    /// the trailing incomplete character for next time.
    fn feed(&mut self, bytes: &[u8], emit: &mut dyn FnMut(&str)) {
        self.carry.extend_from_slice(bytes);
        let valid = match core::str::from_utf8(&self.carry) {
            Ok(s) => s.len(),
            Err(e) => e.valid_up_to(),
        };
        // A leading byte that can never start a character (valid_up_to == 0 with
        // enough bytes to decide) is dropped so the stream can't stall.
        if valid == 0 {
            if self.carry.len() >= 4 {
                self.carry.remove(0);
            }
            return;
        }
        if let Ok(text) = core::str::from_utf8(self.carry.get(..valid).unwrap_or(&[])) {
            emit(text);
        }
        self.carry.drain(..valid);
    }

    fn finish(&mut self, emit: &mut dyn FnMut(&str)) {
        if let Ok(text) = core::str::from_utf8(&self.carry) {
            if !text.is_empty() {
                emit(text);
            }
        }
        self.carry.clear();
    }
}

/// The OPF path named in `container.xml`'s `<rootfile full-path="…"/>`.
fn find_opf(container: &[u8]) -> Option<String> {
    let text = core::str::from_utf8(container).ok()?;
    // `find + ASCII len` is a char boundary; `.get` keeps the slice total.
    let start = text.find("full-path")? + "full-path".len();
    let after = text
        .get(start..)?
        .trim_start()
        .strip_prefix('=')?
        .trim_start();
    let quote = after.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let value = after.get(1..)?; // `after[0]` is the (ASCII) quote
    let end = value.find(quote)?;
    Some(value.get(..end)?.to_string())
}

/// The directory portion of an entry path (`"OPS/content.opf"` → `"OPS"`,
/// `"content.opf"` → `""`). Spine hrefs resolve relative to it.
fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("")
}

/// Resolve a manifest `href` (relative to the OPF directory `base`) to a ZIP
/// entry name: percent-decoded, fragment-stripped, and path-normalised.
fn resolve(base: &str, href: &str) -> String {
    let href = href.split('#').next().unwrap_or(href);
    let href = percent_decode(href);
    let combined = if base.is_empty() {
        href
    } else {
        let mut s = String::from(base);
        s.push('/');
        s.push_str(&href);
        s
    };
    normalize(&combined)
}

/// Collapse `.`/`..` segments in a `/`-separated path.
fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

/// Decode `%XX` escapes in a manifest href (EPUB hrefs are URL-encoded).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    // `.get` drives the loop, so a `%` near the end (no two trailing hex digits)
    // falls through to the literal-copy branch instead of indexing past the end.
    while let Some(&byte) = bytes.get(i) {
        if byte == b'%' {
            let hi = bytes.get(i + 1).and_then(|&b| (b as char).to_digit(16));
            let lo = bytes.get(i + 2).and_then(|&b| (b as char).to_digit(16));
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(byte);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// A manifest `<item>` we keep: a content document's id and href.
struct Item {
    id: String,
    href: String,
}

/// Streaming OPF reader: collects content-document manifest items and the
/// ordered spine `idref`s while never holding the whole OPF. Carries an
/// incomplete `<…>` tag across chunk boundaries.
struct OpfParser {
    items: Vec<Item>,
    idrefs: Vec<String>,
    /// Hrefs of stylesheet manifest items, parsed for class/element emphasis.
    css_hrefs: Vec<String>,
    carry: String,
    /// Set if any growth allocation failed; the caller turns it into a notice.
    out_of_memory: bool,
}

impl OpfParser {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            idrefs: Vec::new(),
            css_hrefs: Vec::new(),
            carry: String::new(),
            out_of_memory: false,
        }
    }

    fn push(&mut self, chunk: &str) {
        if self.out_of_memory {
            return;
        }
        if self.carry.try_reserve(chunk.len()).is_err() {
            self.out_of_memory = true;
            return;
        }
        self.carry.push_str(chunk);
        let buf = core::mem::take(&mut self.carry);
        let mut rest = buf.as_str();
        loop {
            let Some(lt) = rest.find('<') else {
                rest = "";
                break;
            };
            // All offsets here are `find` indices over ASCII `<`/`>` — char
            // boundaries — so the `.get`s are total.
            let tag_start = rest.get(lt..).unwrap_or("");
            let Some(gt) = tag_start.find('>') else {
                // Tag continues past this chunk; carry from '<' onward.
                rest = tag_start;
                break;
            };
            self.tag(tag_start.get(1..gt).unwrap_or(""));
            rest = tag_start.get(gt + 1..).unwrap_or("");
        }
        self.carry = rest.into();
        // A never-closing '<' must not grow the carry unbounded.
        if self.carry.len() > MAX_TAG {
            self.carry.clear();
        }
    }

    /// Handle one tag body (between `<` and `>`).
    fn tag(&mut self, body: &str) {
        let name_end = body
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(body.len());
        match body.get(..name_end).unwrap_or("") {
            "item" => {
                if let Some(href) = attr(body, "href") {
                    if is_content_href(href) {
                        if let Some(id) = attr(body, "id") {
                            if self.items.try_reserve(1).is_err() {
                                self.out_of_memory = true;
                                return;
                            }
                            self.items.push(Item {
                                id: id.to_string(),
                                href: href.to_string(),
                            });
                        }
                    } else if is_css_href(href) {
                        if self.css_hrefs.try_reserve(1).is_err() {
                            self.out_of_memory = true;
                            return;
                        }
                        self.css_hrefs.push(href.to_string());
                    }
                }
            }
            "itemref" => {
                if let Some(idref) = attr(body, "idref") {
                    if self.idrefs.try_reserve(1).is_err() {
                        self.out_of_memory = true;
                        return;
                    }
                    self.idrefs.push(idref.to_string());
                }
            }
            _ => {}
        }
    }

    fn finish(self) -> (Vec<Item>, Vec<String>, Vec<String>) {
        (self.items, self.idrefs, self.css_hrefs)
    }
}

/// Longest incomplete tag buffered between OPF chunks before giving up on it.
const MAX_TAG: usize = 4096;

/// Most stylesheets parsed for a book's emphasis map — a bound against a
/// manifest padded with hundreds of CSS entries. Real books have a handful.
const MAX_STYLESHEETS: usize = 32;

/// Whether a manifest href points at a content document (the only items the
/// spine ever references that we care to keep).
fn is_content_href(href: &str) -> bool {
    has_extension(href, &[".xhtml", ".html", ".htm"])
}

/// Whether a manifest href points at a stylesheet (parsed for class emphasis).
fn is_css_href(href: &str) -> bool {
    has_extension(href, &[".css"])
}

/// Whether `href`'s path (fragment stripped) ends in one of `exts`, case-insensitively.
///
/// Uses `.get(..)` rather than a raw slice: `len - ext.len()` is an arithmetic
/// index, not a `find`-derived one, so on a UTF-8 href (`x€a.css`) it can land
/// mid-char — a raw slice there panics, `.get(..)` returns `None`.
fn has_extension(href: &str, exts: &[&str]) -> bool {
    let path = href.split('#').next().unwrap_or(href);
    exts.iter().any(|ext| {
        path.len() >= ext.len()
            && path
                .get(path.len() - ext.len()..)
                .is_some_and(|tail| tail.eq_ignore_ascii_case(ext))
    })
}

/// Read the value of attribute `key` from a tag body, tolerating single or
/// double quotes and surrounding whitespace. Matches only whole attribute names
/// (so `id` does not match inside `idref`).
fn attr<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let mut search = body;
    loop {
        let at = search.find(key)?;
        // `at >= 1` here (the `at == 0` short-circuit), so `at - 1` can't
        // underflow; `.get` on the bytes keeps it panic-free anyway. `at +
        // key.len()` is a char boundary (`key` is ASCII).
        let before_ok = at == 0
            || search
                .as_bytes()
                .get(at - 1)
                .is_some_and(u8::is_ascii_whitespace);
        let after = search.get(at + key.len()..).unwrap_or("");
        let after_ok = after
            .chars()
            .next()
            .is_some_and(|c| c == '=' || c.is_whitespace());
        if before_ok && after_ok {
            let after = after.trim_start().strip_prefix('=')?.trim_start();
            let quote = after.chars().next()?;
            if quote == '"' || quote == '\'' {
                let value = after.get(1..)?; // `after[0]` is the quote
                let end = value.find(quote)?;
                return value.get(..end);
            }
        }
        search = search.get(at + key.len()..).unwrap_or("");
    }
}

#[cfg(test)]
pub(crate) mod tests {
    extern crate std;

    use std::string::{String, ToString};
    use std::vec::Vec;

    use super::*;
    use crate::doc::structured::StructuredDocument;
    use crate::doc::Document;
    use crate::test_support::MemStorage;

    /// Build a minimal but real EPUB (STORE + DEFLATE entries, valid central
    /// directory) with the given content documents in spine order. Shared with
    /// the cache-builder tests in [`super::super`].
    pub(crate) fn build_epub(sections: &[(&str, &str)]) -> Vec<u8> {
        let mut manifest = String::new();
        let mut spine = String::new();
        let mut entries: Vec<(String, Vec<u8>)> = Vec::new();

        entries.push(("mimetype".into(), b"application/epub+zip".to_vec()));
        let container = "<?xml version=\"1.0\"?><container><rootfiles>\
            <rootfile full-path=\"OPS/content.opf\"/></rootfiles></container>";
        entries.push((
            "META-INF/container.xml".into(),
            container.as_bytes().to_vec(),
        ));

        for (i, (_title, body)) in sections.iter().enumerate() {
            let href = std::format!("s{i}.xhtml");
            let id = std::format!("s{i}");
            manifest.push_str(&std::format!(
                "<item id=\"{id}\" href=\"{href}\" media-type=\"application/xhtml+xml\"/>"
            ));
            spine.push_str(&std::format!("<itemref idref=\"{id}\"/>"));
            let doc = std::format!("<html><body>{body}</body></html>");
            entries.push((std::format!("OPS/{href}"), doc.into_bytes()));
        }
        let opf = std::format!(
            "<package><manifest>{manifest}</manifest><spine>{spine}</spine></package>"
        );
        entries.push(("OPS/content.opf".into(), opf.into_bytes()));

        let refs: Vec<(&str, &[u8])> = entries
            .iter()
            .map(|(n, d)| (n.as_str(), d.as_slice()))
            .collect();
        super::zip::tests::build_zip(&refs)
    }

    /// Build a one-section EPUB whose manifest lists a stylesheet (`css`), so the
    /// full external-CSS path is exercised: manifest → read the sheet → emphasis
    /// map → styled runs. `body` is the section's XHTML body.
    fn build_epub_with_css(css: &str, body: &str) -> Vec<u8> {
        let container = "<?xml version=\"1.0\"?><container><rootfiles>\
            <rootfile full-path=\"OPS/content.opf\"/></rootfiles></container>";
        let opf = "<package><manifest>\
            <item id=\"s0\" href=\"s0.xhtml\" media-type=\"application/xhtml+xml\"/>\
            <item id=\"css0\" href=\"style.css\" media-type=\"text/css\"/>\
            </manifest><spine><itemref idref=\"s0\"/></spine></package>";
        let doc = std::format!("<html><body>{body}</body></html>");
        let entries: Vec<(&str, &[u8])> = std::vec![
            ("mimetype", b"application/epub+zip".as_slice()),
            ("META-INF/container.xml", container.as_bytes()),
            ("OPS/content.opf", opf.as_bytes()),
            ("OPS/style.css", css.as_bytes()),
            ("OPS/s0.xhtml", doc.as_bytes()),
        ];
        super::zip::tests::build_zip(&entries)
    }

    /// The `(text, style)` runs of the first block of a single-section book.
    fn first_block_runs(
        epub: &Epub,
        storage: &mut MemStorage,
    ) -> Vec<(String, crate::doc::InlineStyle)> {
        let mut records = Vec::new();
        let mut section = epub.section_text(0, storage).expect("section");
        while section.pump(storage, &mut records).expect("pump") {}
        let mut decode_storage = MemStorage::default();
        decode_storage.seed("/d.fbk", &records);
        let mut doc = StructuredDocument::new("/d.fbk".to_string());
        let mut buf = std::vec![0u8; 8192];
        let read = doc
            .block_at(0, &mut decode_storage, &mut buf)
            .expect("decode")
            .expect("one block");
        read.block
            .text()
            .expect("text block")
            .runs
            .iter()
            .map(|r| (r.text.to_string(), r.style))
            .collect()
    }

    #[test]
    fn opf_parser_collects_css_hrefs_separately_from_content() {
        let opf = "<package><manifest>\
            <item id=\"s0\" href=\"s0.xhtml\" media-type=\"application/xhtml+xml\"/>\
            <item id=\"css0\" href=\"style.css\" media-type=\"text/css\"/>\
            </manifest><spine><itemref idref=\"s0\"/></spine></package>";
        let mut p = OpfParser::new();
        p.push(opf);
        let (items, idrefs, css) = p.finish();
        assert_eq!(items.len(), 1, "one content item");
        assert_eq!(idrefs, std::vec!["s0".to_string()]);
        assert_eq!(
            css,
            std::vec!["style.css".to_string()],
            "css item collected"
        );
    }

    #[test]
    fn a_linked_stylesheet_resolves_class_emphasis_into_runs() {
        use crate::doc::InlineStyle;
        let mut storage = MemStorage::default();
        storage.seed(
            "/book.epub",
            &build_epub_with_css(
                ".i { font-style: italic }",
                "<p>plain <span class=\"i\">slanted</span></p>",
            ),
        );
        let epub = Epub::open("/book.epub", &mut storage).expect("open");
        assert_eq!(
            epub.rule_count(),
            1,
            "the linked stylesheet's rule was parsed"
        );
        assert_eq!(
            first_block_runs(&epub, &mut storage),
            std::vec![
                ("plain ".to_string(), InlineStyle::PLAIN),
                ("slanted".to_string(), InlineStyle::ITALIC),
            ]
        );
    }

    /// Decode the whole book to one string of block texts (in reading order):
    /// pump every section to block records, then read them back through the real
    /// [`StructuredDocument`], joining each block's text with a newline.
    fn full_text(epub: &Epub, storage: &mut MemStorage) -> String {
        let mut records = Vec::new();
        for idx in 0..epub.section_count() {
            let mut section = epub.section_text(idx, storage).expect("section");
            while section.pump(storage, &mut records).expect("pump") {}
        }

        let mut decode_storage = MemStorage::default();
        decode_storage.seed("/decode.fbk", &records);
        let mut doc = StructuredDocument::new("/decode.fbk".to_string());
        let mut out = String::new();
        let mut at = 0u64;
        let mut buf = std::vec![0u8; 8192];
        while let Some(read) = doc
            .block_at(at, &mut decode_storage, &mut buf)
            .expect("decode")
        {
            if let Some(text) = read.block.text() {
                for run in &text.runs {
                    out.push_str(run.text);
                }
            }
            out.push('\n');
            at = read.next;
        }
        out
    }

    #[test]
    fn opens_and_reads_spine_in_order() {
        let mut storage = MemStorage::default();
        storage.seed(
            "/book.epub",
            &build_epub(&[
                ("one", "<h1>Chapter One</h1><p>First body.</p>"),
                ("two", "<p>Second body &amp; more.</p>"),
            ]),
        );
        let epub = Epub::open("/book.epub", &mut storage).expect("open epub");
        assert_eq!(epub.section_count(), 2);
        let text = full_text(&epub, &mut storage);
        assert!(text.contains("Chapter One"), "got: {text:?}");
        assert!(text.contains("First body."));
        // Section order preserved and entities decoded.
        let one = text.find("First body.").unwrap();
        let two = text.find("Second body & more.").unwrap();
        assert!(one < two, "spine order must be preserved");
    }

    #[test]
    fn resolve_normalizes_relative_hrefs() {
        assert_eq!(resolve("OPS", "c01.xhtml"), "OPS/c01.xhtml");
        assert_eq!(
            resolve("OPS/text", "../images/../c01.xhtml"),
            "OPS/c01.xhtml"
        );
        assert_eq!(resolve("", "c01.xhtml"), "c01.xhtml");
        assert_eq!(resolve("OPS", "a%20b.xhtml"), "OPS/a b.xhtml");
    }

    #[test]
    fn find_opf_pulls_the_rootfile_path() {
        let container = b"<container><rootfiles><rootfile full-path='OEBPS/pkg.opf' \
            media-type='application/oebps-package+xml'/></rootfiles></container>";
        assert_eq!(find_opf(container).as_deref(), Some("OEBPS/pkg.opf"));
    }

    #[test]
    fn has_extension_handles_non_ascii_hrefs_without_panicking() {
        // A UTF-8 href where `len - ".xhtml".len()` lands mid-char used to panic
        // the raw slice. It must classify without panicking.
        assert!(is_css_href("x\u{20AC}a.css"));
        assert!(!is_content_href("x\u{20AC}a.css"));
        assert!(is_content_href("ch\u{20AC}1.xhtml"));
        // Shorter than the extension: no underflow, just false.
        assert!(!is_css_href("\u{20AC}"));
    }

    #[test]
    fn attr_matches_whole_names_only() {
        let body = "item id=\"s1\" href=\"a.xhtml\" idref=\"nope\"";
        assert_eq!(attr(body, "id"), Some("s1"));
        assert_eq!(attr(body, "href"), Some("a.xhtml"));
        assert_eq!(attr(body, "idref"), Some("nope"));
    }

    #[test]
    fn a_non_epub_is_rejected() {
        let mut storage = MemStorage::default();
        storage.seed("/x.epub", b"definitely not a zip");
        assert!(matches!(
            Epub::open("/x.epub", &mut storage),
            Err(EpubError::Zip(_))
        ));
    }
}
