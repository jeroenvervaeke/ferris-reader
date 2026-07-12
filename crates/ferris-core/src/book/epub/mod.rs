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

mod xhtml;
mod zip;

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use ferris_hal::{Storage, StorageError};

use self::xhtml::BlockEmitter;
use self::zip::{Archive, EntryReader, ZipError};

/// A parsed EPUB: its ZIP archive and the resolved reading order as indices
/// into the archive's entry list (never the paths again — those already live in
/// the archive). Cheap to hold — the heavy per-section decode happens only while
/// a [`SectionText`] is alive.
pub struct Epub {
    archive: Archive,
    spine: Vec<usize>,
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
        let (items, idrefs) = parser.finish();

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
        Ok(Self { archive, spine })
    }

    /// Number of spine sections (reading-order documents).
    #[must_use]
    pub fn section_count(&self) -> usize {
        self.spine.len()
    }

    /// Spine section indices ordered by their position on disk. Decoding in
    /// this order reads the EPUB front-to-back in one forward pass; the caller
    /// reorders the result back into spine order. This matters enormously on
    /// the device, where a spine whose documents are scattered through an
    /// 11 MB archive (they routinely are) would otherwise force an O(offset)
    /// FAT walk per section — minutes instead of seconds.
    #[must_use]
    pub fn file_order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.spine.len()).collect();
        order.sort_by_key(|&i| self.archive.entry_offset_at(self.spine[i]).unwrap_or(0));
        order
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
            emitter: BlockEmitter::new(),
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
        if let Ok(text) = core::str::from_utf8(&self.carry[..valid]) {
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
    let after = &text[text.find("full-path")? + "full-path".len()..];
    let after = after.trim_start().strip_prefix('=')?.trim_start();
    let quote = after.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let value = &after[1..];
    Some(value[..value.find(quote)?].to_string())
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
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Some(hi) = (bytes[i + 1] as char).to_digit(16) {
                if let Some(lo) = (bytes[i + 2] as char).to_digit(16) {
                    out.push((hi * 16 + lo) as u8);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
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
    carry: String,
    /// Set if any growth allocation failed; the caller turns it into a notice.
    out_of_memory: bool,
}

impl OpfParser {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            idrefs: Vec::new(),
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
            let tag_start = &rest[lt..];
            let Some(gt) = tag_start.find('>') else {
                // Tag continues past this chunk; carry from '<' onward.
                rest = tag_start;
                break;
            };
            self.tag(&tag_start[1..gt]);
            rest = &tag_start[gt + 1..];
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
        match &body[..name_end] {
            "item" => {
                if let (Some(id), Some(href)) = (attr(body, "id"), attr(body, "href")) {
                    if is_content_href(href) {
                        if self.items.try_reserve(1).is_err() {
                            self.out_of_memory = true;
                            return;
                        }
                        self.items.push(Item {
                            id: id.to_string(),
                            href: href.to_string(),
                        });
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

    fn finish(self) -> (Vec<Item>, Vec<String>) {
        (self.items, self.idrefs)
    }
}

/// Longest incomplete tag buffered between OPF chunks before giving up on it.
const MAX_TAG: usize = 4096;

/// Whether a manifest href points at a content document (the only items the
/// spine ever references that we care to keep).
fn is_content_href(href: &str) -> bool {
    let path = href.split('#').next().unwrap_or(href);
    [".xhtml", ".html", ".htm"].iter().any(|ext| {
        path.len() >= ext.len() && path[path.len() - ext.len()..].eq_ignore_ascii_case(ext)
    })
}

/// Read the value of attribute `key` from a tag body, tolerating single or
/// double quotes and surrounding whitespace. Matches only whole attribute names
/// (so `id` does not match inside `idref`).
fn attr<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let mut search = body;
    loop {
        let at = search.find(key)?;
        let before_ok = at == 0 || search.as_bytes()[at - 1].is_ascii_whitespace();
        let after = &search[at + key.len()..];
        let after_ok = after
            .chars()
            .next()
            .is_some_and(|c| c == '=' || c.is_whitespace());
        if before_ok && after_ok {
            let after = after.trim_start().strip_prefix('=')?.trim_start();
            let quote = after.chars().next()?;
            if quote == '"' || quote == '\'' {
                let value = &after[1..];
                return Some(&value[..value.find(quote)?]);
            }
        }
        search = &search[at + key.len()..];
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
