//! A minimal, streaming ZIP reader — just enough of the format to read an
//! EPUB's text on a device with ~380 KB of RAM.
//!
//! Scope, and why each choice is forced by the target:
//! - **Central-directory driven.** The directory at the file tail is the
//!   authoritative entry list (real EPUBs set the streaming "data descriptor"
//!   flag, so local headers alone can't be trusted for sizes). Finding it needs
//!   the file length — hence [`Storage::len`].
//! - **Directory parsed in a rolling buffer, entries filtered to content
//!   documents.** A picture-heavy book has hundreds of image/font entries;
//!   keeping them all would cost tens of KB. We retain only the handful of
//!   markup and stylesheet entries ([`is_content`]) the reader ever opens.
//! - **Entries streamed, never buffered whole.** [`stream`](Archive::stream)
//!   feeds decompressed bytes to a sink in [`OUT_CHUNK`] pieces, inflating with
//!   a bounded window, so a 140 KB chapter costs a fixed ~50 KB of scratch, not
//!   its full size. The decode itself lives in [`reader`].
//!
//! Only STORE and DEFLATE are handled (every real EPUB entry is one of them);
//! encryption, zip64, and other methods are reported as errors rather than
//! mis-read.

mod reader;

use alloc::string::String;
use alloc::vec::Vec;

use ferris_hal::{Storage, StorageError};

pub use reader::EntryReader;

/// A parsed ZIP central directory: the content entries and the file they live
/// in. Reading an entry re-opens the file through [`Storage`], so an `Archive`
/// is cheap to hold (no file handle, no buffered data).
pub struct Archive {
    path: String,
    entries: Vec<Entry>,
}

/// Why reading a ZIP failed. Coarse on purpose — the reader turns any of these
/// into one "can't open this EPUB" notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZipError {
    /// Underlying storage failure (no card, I/O error).
    Storage(StorageError),
    /// No end-of-central-directory record: not a ZIP (or truncated).
    NotAZip,
    /// A feature this reader does not implement (encryption, zip64, an unknown
    /// compression method).
    Unsupported,
    /// Structurally broken: bad signature, inconsistent sizes, truncated body.
    Corrupt,
    /// The requested entry name is not in the archive.
    NotFound,
    /// A decode buffer could not be allocated (the book is too large for the
    /// free heap). Surfaced instead of panicking so the reader can decline the
    /// book gracefully.
    OutOfMemory,
}

/// Fallibly reserve `additional` more elements in `vec`, mapping a reservation
/// failure to [`ZipError::OutOfMemory`] rather than the default panic.
fn reserve<T>(vec: &mut Vec<T>, additional: usize) -> Result<(), ZipError> {
    vec.try_reserve(additional)
        .map_err(|_| ZipError::OutOfMemory)
}

/// Allocate a zeroed byte buffer of `len` fallibly.
fn alloc_bytes(len: usize) -> Result<Vec<u8>, ZipError> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(len)
        .map_err(|_| ZipError::OutOfMemory)?;
    buf.resize(len, 0);
    Ok(buf)
}

impl From<StorageError> for ZipError {
    fn from(e: StorageError) -> Self {
        ZipError::Storage(e)
    }
}

impl Archive {
    /// Parse the central directory of the ZIP at `path`.
    pub fn open(path: &str, storage: &mut dyn Storage) -> Result<Self, ZipError> {
        let size = storage.len(path)?;
        let eocd = find_eocd(path, size, storage)?;
        let entries = read_directory(path, &eocd, storage)?;
        Ok(Self {
            path: String::from(path),
            entries,
        })
    }

    /// Whether a content entry with exactly this name exists.
    #[must_use]
    pub fn has(&self, name: &str) -> bool {
        self.entry(name).is_some()
    }

    /// The index of the content entry named `name`, for callers that keep a set
    /// of entries and want to refer to them without re-storing their paths (the
    /// spine does this — see [`super::Epub`]).
    #[must_use]
    pub fn entry_index(&self, name: &str) -> Option<usize> {
        self.entries.iter().position(|e| e.name == name)
    }

    /// Read a whole (small) entry into memory — for the container manifest and
    /// the OPF, which are a few KB. `cap` bounds the decompressed size so a
    /// hostile entry can't exhaust the heap.
    pub fn read_small(
        &self,
        name: &str,
        cap: usize,
        storage: &mut dyn Storage,
    ) -> Result<Vec<u8>, ZipError> {
        let mut out = Vec::new();
        let mut fail: Option<ZipError> = None;
        self.stream(name, storage, &mut |chunk| {
            if out.len() + chunk.len() > cap {
                fail = Some(ZipError::Corrupt);
                return false;
            }
            if reserve(&mut out, chunk.len()).is_err() {
                fail = Some(ZipError::OutOfMemory);
                return false;
            }
            out.extend_from_slice(chunk);
            true
        })?;
        if let Some(err) = fail {
            return Err(err);
        }
        Ok(out)
    }

    /// Stream an entry's decompressed bytes to `sink` in [`OUT_CHUNK`] pieces,
    /// holding the storage borrow throughout. Convenient when nothing else
    /// needs the storage mid-decode (the small manifest reads). To interleave
    /// decode with writes to the *same* storage — the text-cache build — drive
    /// an [`EntryReader`] with [`open_entry`](Archive::open_entry) instead.
    pub fn stream(
        &self,
        name: &str,
        storage: &mut dyn Storage,
        sink: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Result<(), ZipError> {
        let mut reader = self.open_entry(name, storage)?;
        while reader.pump(storage, sink)? {}
        Ok(())
    }

    /// Begin a resumable, one-step-at-a-time decode of an entry. Each
    /// [`EntryReader::pump`] reads at most one compressed chunk and emits one
    /// decompressed block, so a caller can flush that block to storage between
    /// pumps without ever holding two `&mut Storage` borrows at once.
    pub fn open_entry(
        &self,
        name: &str,
        storage: &mut dyn Storage,
    ) -> Result<EntryReader, ZipError> {
        let entry = self.entry(name).ok_or(ZipError::NotFound)?;
        self.open_entry_ref(entry, storage)
    }

    /// Like [`open_entry`](Archive::open_entry) but addressed by the entry index
    /// (from [`entry_index`](Archive::entry_index)), so a caller holding indices
    /// need not carry the entry names too.
    pub fn open_entry_at(
        &self,
        index: usize,
        storage: &mut dyn Storage,
    ) -> Result<EntryReader, ZipError> {
        let entry = self.entries.get(index).ok_or(ZipError::NotFound)?;
        self.open_entry_ref(entry, storage)
    }

    fn open_entry_ref(
        &self,
        entry: &Entry,
        storage: &mut dyn Storage,
    ) -> Result<EntryReader, ZipError> {
        if entry.encrypted {
            return Err(ZipError::Unsupported);
        }
        if entry.method != METHOD_STORE && entry.method != METHOD_DEFLATE {
            return Err(ZipError::Unsupported);
        }
        let data_start = self.entry_data_start(entry, storage)?;
        EntryReader::new(self.path.clone(), entry.method, entry.comp_size, data_start)
    }

    fn entry(&self, name: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.name == name)
    }

    /// The byte offset where an entry's (compressed) data begins. The local
    /// header repeats the name/extra lengths, which may differ from the central
    /// directory's, so they must be read here rather than assumed.
    fn entry_data_start(&self, entry: &Entry, storage: &mut dyn Storage) -> Result<u64, ZipError> {
        let mut header = [0u8; LOCAL_HEADER_LEN];
        let n = storage.read_at(&self.path, entry.local_offset, &mut header)?;
        if n < LOCAL_HEADER_LEN || u32_le(&header, 0) != Some(SIG_LOCAL) {
            return Err(ZipError::Corrupt);
        }
        let name_len = u16_le(&header, 26).ok_or(ZipError::Corrupt)? as u64;
        let extra_len = u16_le(&header, 28).ok_or(ZipError::Corrupt)? as u64;
        Ok(entry.local_offset + LOCAL_HEADER_LEN as u64 + name_len + extra_len)
    }
}

/// One entry we keep: a markup/manifest document or stylesheet, with the fields
/// needed to locate and decompress it. Image/font entries are filtered out at
/// parse time.
struct Entry {
    name: String,
    method: u16,
    encrypted: bool,
    comp_size: u64,
    local_offset: u64,
}

// ZIP record signatures (little-endian on disk).
const SIG_EOCD: u32 = 0x0605_4b50;
const SIG_CDIR: u32 = 0x0201_4b50;
const SIG_LOCAL: u32 = 0x0403_4b50;

const EOCD_LEN: usize = 22;
const CDIR_HEADER_LEN: usize = 46;
const LOCAL_HEADER_LEN: usize = 30;

const METHOD_STORE: u16 = 0;
const METHOD_DEFLATE: u16 = 8;

/// General-purpose-flag bit 0: the entry is encrypted.
const FLAG_ENCRYPTED: u16 = 1 << 0;
/// A zip64 size/offset sentinel — unsupported (real EPUBs are well under 4 GB).
const ZIP64_SENTINEL: u32 = 0xFFFF_FFFF;

/// Compressed input read granularity.
const IN_CHUNK: usize = 4096;
/// Decompressed output granularity handed to the sink.
const OUT_CHUNK: usize = 8192;
/// How far back from the file end to scan for the EOCD. EPUBs carry no ZIP
/// comment, so the record sits in the final 22 bytes; the slack tolerates the
/// rare short comment.
const EOCD_SCAN: usize = EOCD_LEN + 256;
/// Cap on the central directory we will walk, bounding a hostile archive.
const MAX_DIRECTORY: u64 = 1024 * 1024;

/// The located end-of-central-directory fields the parser needs.
struct Eocd {
    directory_offset: u64,
    directory_size: u64,
    entry_count: u16,
}

/// Scan the file tail for the end-of-central-directory record.
fn find_eocd(path: &str, size: u64, storage: &mut dyn Storage) -> Result<Eocd, ZipError> {
    if size < EOCD_LEN as u64 {
        return Err(ZipError::NotAZip);
    }
    let scan = (size.min(EOCD_SCAN as u64)) as usize;
    let mut tail = alloc_bytes(scan)?;
    let start = size - scan as u64;
    let n = storage.read_at(path, start, &mut tail)?;
    if n < EOCD_LEN {
        return Err(ZipError::NotAZip);
    }
    // The record closest to the end is the real one (a comment could contain
    // the signature bytes, though EPUBs have no comment).
    let sig_pos = (0..=n - EOCD_LEN)
        .rev()
        .find(|&i| u32_le(&tail, i) == Some(SIG_EOCD))
        .ok_or(ZipError::NotAZip)?;
    // `sig_pos` is a found offset `< n <= tail.len()`; an empty fallback would
    // make the `u16_le`/`u32_le` reads below fail as `Corrupt`, never panic.
    let rec = tail.get(sig_pos..).unwrap_or(&[]);
    let entry_count = u16_le(rec, 10).ok_or(ZipError::Corrupt)?;
    let directory_size = u32_le(rec, 12).ok_or(ZipError::Corrupt)? as u64;
    let directory_offset = u32_le(rec, 16).ok_or(ZipError::Corrupt)?;
    if directory_offset == ZIP64_SENTINEL {
        return Err(ZipError::Unsupported);
    }
    if directory_size > MAX_DIRECTORY {
        return Err(ZipError::Unsupported);
    }
    Ok(Eocd {
        directory_offset: directory_offset as u64,
        directory_size,
        entry_count,
    })
}

/// Walk the central directory in a rolling buffer, keeping only content
/// entries. Never buffers more than one chunk plus one header at a time.
fn read_directory(
    path: &str,
    eocd: &Eocd,
    storage: &mut dyn Storage,
) -> Result<Vec<Entry>, ZipError> {
    let mut entries = Vec::new();
    let mut buf: Vec<u8> = Vec::new();
    let mut dir_read = 0u64; // bytes of the directory pulled from storage
    let mut chunk = alloc_bytes(IN_CHUNK)?;

    for _ in 0..eocd.entry_count {
        // Ensure the fixed header is present.
        fill(
            path,
            eocd,
            &mut buf,
            &mut dir_read,
            &mut chunk,
            CDIR_HEADER_LEN,
            storage,
        )?;
        if buf.len() < CDIR_HEADER_LEN || u32_le(&buf, 0) != Some(SIG_CDIR) {
            return Err(ZipError::Corrupt);
        }
        let flags = u16_le(&buf, 8).ok_or(ZipError::Corrupt)?;
        let method = u16_le(&buf, 10).ok_or(ZipError::Corrupt)?;
        let comp_size = u32_le(&buf, 20).ok_or(ZipError::Corrupt)?;
        let uncomp_size = u32_le(&buf, 24).ok_or(ZipError::Corrupt)?;
        let name_len = u16_le(&buf, 28).ok_or(ZipError::Corrupt)? as usize;
        let extra_len = u16_le(&buf, 30).ok_or(ZipError::Corrupt)? as usize;
        let comment_len = u16_le(&buf, 32).ok_or(ZipError::Corrupt)? as usize;
        let local_offset = u32_le(&buf, 42).ok_or(ZipError::Corrupt)?;
        let total = CDIR_HEADER_LEN + name_len + extra_len + comment_len;

        // Ensure the variable-length remainder (mainly the name) is present.
        fill(
            path,
            eocd,
            &mut buf,
            &mut dir_read,
            &mut chunk,
            total,
            storage,
        )?;
        if buf.len() < total {
            return Err(ZipError::Corrupt);
        }
        let name_bytes = buf.get(CDIR_HEADER_LEN..CDIR_HEADER_LEN + name_len);
        if let Some(name) = name_bytes.and_then(|b| core::str::from_utf8(b).ok()) {
            if is_content(name)
                && comp_size != ZIP64_SENTINEL
                && uncomp_size != ZIP64_SENTINEL
                && local_offset != ZIP64_SENTINEL
            {
                reserve(&mut entries, 1)?;
                entries.push(Entry {
                    name: String::from(name),
                    method,
                    encrypted: flags & FLAG_ENCRYPTED != 0,
                    comp_size: comp_size as u64,
                    local_offset: local_offset as u64,
                });
            }
        }
        buf.drain(..total);
    }
    Ok(entries)
}

/// Grow `buf` to at least `need` bytes by pulling more of the central directory
/// from storage (bounded by its declared size). A short read before `need` is
/// left for the caller to detect.
fn fill(
    path: &str,
    eocd: &Eocd,
    buf: &mut Vec<u8>,
    dir_read: &mut u64,
    chunk: &mut [u8],
    need: usize,
    storage: &mut dyn Storage,
) -> Result<(), ZipError> {
    while buf.len() < need && *dir_read < eocd.directory_size {
        let want = (eocd.directory_size - *dir_read).min(chunk.len() as u64) as usize;
        // `want <= chunk.len()`, so this borrows the whole prefix; `.get_mut`
        // keeps it panic-free.
        let Some(dst) = chunk.get_mut(..want) else {
            break;
        };
        let n = storage.read_at(path, eocd.directory_offset + *dir_read, dst)?;
        if n == 0 {
            break;
        }
        reserve(buf, n)?;
        buf.extend_from_slice(chunk.get(..n).unwrap_or(&[]));
        *dir_read += n as u64;
    }
    Ok(())
}

/// Entries the reader might open: the markup and manifest documents, plus the
/// stylesheets the decoder reads for class/inline emphasis. Everything else
/// (images, fonts, JS) is skipped so the kept set stays tiny.
fn is_content(name: &str) -> bool {
    const EXTS: &[&str] = &[".xhtml", ".html", ".htm", ".opf", ".xml", ".ncx", ".css"];
    EXTS.iter().any(|ext| ends_with_ci(name, ext))
}

fn ends_with_ci(name: &str, suffix: &str) -> bool {
    // `.get` (not a raw slice) so a UTF-8 entry name whose `len - suffix.len()`
    // lands mid-char returns `None` instead of panicking.
    name.len() >= suffix.len()
        && name
            .get(name.len() - suffix.len()..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
}

fn u16_le(b: &[u8], i: usize) -> Option<u16> {
    b.get(i..i + 2)
        .and_then(|s| s.try_into().ok())
        .map(u16::from_le_bytes)
}

fn u32_le(b: &[u8], i: usize) -> Option<u32> {
    b.get(i..i + 4)
        .and_then(|s| s.try_into().ok())
        .map(u32::from_le_bytes)
}

#[cfg(test)]
pub(crate) mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::*;
    use crate::test_support::MemStorage;

    /// Build a minimal ZIP in memory: a STORE entry and a DEFLATE entry, with a
    /// well-formed central directory. Enough to exercise the real parse + both
    /// decompression paths (and the EPUB tests' fixtures) without a `zip`-writer
    /// dependency.
    pub(crate) fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut directory = Vec::new();
        let mut offsets = Vec::new();

        for (i, (name, data)) in entries.iter().enumerate() {
            let deflate = i % 2 == 1; // alternate STORE / DEFLATE to cover both
            let stored: Vec<u8> = if deflate {
                miniz_oxide::deflate::compress_to_vec(data, 6)
            } else {
                data.to_vec()
            };
            let method: u16 = if deflate { 8 } else { 0 };
            offsets.push(out.len() as u32);

            // Local file header.
            out.extend_from_slice(&SIG_LOCAL.to_le_bytes());
            out.extend_from_slice(&[0; 4]); // version + flags
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&[0; 8]); // time/date + crc (unchecked)
            out.extend_from_slice(&(stored.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&stored);

            // Central directory header for this entry.
            directory.extend_from_slice(&SIG_CDIR.to_le_bytes());
            directory.extend_from_slice(&[0; 6]); // versions + flags
            directory.extend_from_slice(&method.to_le_bytes());
            directory.extend_from_slice(&[0; 8]); // time/date + crc
            directory.extend_from_slice(&(stored.len() as u32).to_le_bytes());
            directory.extend_from_slice(&(data.len() as u32).to_le_bytes());
            directory.extend_from_slice(&(name.len() as u16).to_le_bytes());
            directory.extend_from_slice(&[0; 6]); // extra/comment len + disk start
            directory.extend_from_slice(&[0; 2]); // internal attrs
            directory.extend_from_slice(&[0; 4]); // external attrs
            directory.extend_from_slice(&offsets[i].to_le_bytes()); // local header offset
            directory.extend_from_slice(name.as_bytes());
        }

        let dir_offset = out.len() as u32;
        let dir_size = directory.len() as u32;
        out.extend_from_slice(&directory);

        // End of central directory.
        out.extend_from_slice(&SIG_EOCD.to_le_bytes());
        out.extend_from_slice(&[0; 4]); // disk numbers
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&dir_size.to_le_bytes());
        out.extend_from_slice(&dir_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
        out
    }

    fn read_all(archive: &Archive, name: &str, storage: &mut MemStorage) -> Vec<u8> {
        let mut out = Vec::new();
        archive
            .stream(name, storage, &mut |chunk| {
                out.extend_from_slice(chunk);
                true
            })
            .expect("stream entry");
        out
    }

    #[test]
    fn reads_stored_and_deflated_entries() {
        // `build_zip` stores even entries and deflates odd ones, so this covers
        // both decode paths; a chapter larger than one chunk exercises the
        // streaming refill.
        let big = std::vec![b'x'; 50_000]; // compressible, multi-chunk
        let mut storage = MemStorage::default();
        storage.seed(
            "/book.epub",
            &build_zip(&[("OPS/a.xhtml", b"stored bytes"), ("OPS/b.xhtml", &big)]),
        );
        let archive = Archive::open("/book.epub", &mut storage).expect("open");
        assert_eq!(
            read_all(&archive, "OPS/a.xhtml", &mut storage),
            b"stored bytes"
        ); // STORE
        assert_eq!(read_all(&archive, "OPS/b.xhtml", &mut storage), big); // DEFLATE
    }

    #[test]
    fn keeps_markup_and_css_but_filters_images_and_fonts() {
        let mut storage = MemStorage::default();
        storage.seed(
            "/book.epub",
            &build_zip(&[
                ("OPS/ch1.xhtml", b"<p>hi</p>"),
                ("OPS/style.css", b".i{font-style:italic}"),
                ("images/cover.jpg", b"\xFF\xD8\xFF"),
                ("fonts/serif.otf", b"OTTO"),
            ]),
        );
        let archive = Archive::open("/book.epub", &mut storage).expect("open");
        assert!(archive.has("OPS/ch1.xhtml"));
        assert!(
            archive.has("OPS/style.css"),
            "stylesheets are kept for emphasis"
        );
        assert!(!archive.has("images/cover.jpg"), "images are not kept");
        assert!(!archive.has("fonts/serif.otf"), "fonts are not kept");
    }

    #[test]
    fn missing_entry_is_not_found() {
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &build_zip(&[("OPS/ch1.xhtml", b"<p>hi</p>")]));
        let archive = Archive::open("/book.epub", &mut storage).expect("open");
        let mut sink = |_: &[u8]| true;
        assert_eq!(
            archive.stream("nope", &mut storage, &mut sink),
            Err(ZipError::NotFound)
        );
    }

    #[test]
    fn non_zip_is_rejected() {
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", b"not a zip file at all, just some bytes");
        assert!(matches!(
            Archive::open("/book.epub", &mut storage),
            Err(ZipError::NotAZip)
        ));
    }

    #[test]
    fn an_impossible_allocation_is_an_error_not_a_panic() {
        // The fallible-allocation helpers back every decode buffer; an
        // allocation too large for the heap must surface `OutOfMemory` (which
        // the reader turns into a notice) rather than aborting.
        assert_eq!(alloc_bytes(usize::MAX), Err(ZipError::OutOfMemory));
        let mut v: Vec<u8> = Vec::new();
        assert_eq!(reserve(&mut v, usize::MAX), Err(ZipError::OutOfMemory));
    }
}
