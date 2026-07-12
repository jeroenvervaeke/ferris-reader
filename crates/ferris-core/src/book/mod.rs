//! Turning book files into the block records the reader pages.
//!
//! The reader understands one thing: a [`Document`](crate::doc::Document) — a
//! stream of blocks it pages one at a time, never holding a whole book in RAM.
//! A `.txt` is one such document; this module is the bridge for richer formats —
//! currently EPUB — decoding a book *once* into a structured block cache on
//! storage ([`crate::doc::structured`]), after which the reader pages that cache
//! through a [`StructuredDocument`](crate::doc::structured::StructuredDocument).
//!
//! Two things fall out of that choice, both deliberate:
//! - **Separation.** All parsing (ZIP, XHTML, the OPF spine) lives here and in
//!   [`epub`]; rendering stays entirely in the reader, which is unaware EPUB
//!   exists.
//! - **The cache is the point.** The expensive zip+XHTML decode runs once per
//!   book, not on every page turn, and the result is random-accessible on the
//!   SD card — so resume and back-paging stay instant, on a device whose heap
//!   can't hold a single 140 KB chapter, let alone the book. Unlike a flat
//!   `.txt`, the block cache keeps the structure the reader renders (headings,
//!   rules) and reserves room for what comes next (images).

mod epub;

use alloc::string::{String, ToString};

use ferris_hal::{Storage, StorageError};

use crate::state_paths::{CACHE_DIR, FERRIS_DIR};

pub use epub::EpubError;

/// Ensure a structured block cache exists for the EPUB at `epub_path`, returning
/// the cache file's path for a [`StructuredDocument`](crate::doc::structured::StructuredDocument)
/// to page. The cache is built on first open (streaming, bounded memory); later
/// opens find it and return at once — unless `force` is set (the "disable cache"
/// debug setting), which re-decodes every time so a decoder change takes effect
/// without bumping [`CACHE_FORMAT`] or clearing the card.
pub fn open_epub(
    epub_path: &str,
    storage: &mut dyn Storage,
    force: bool,
) -> Result<String, EpubError> {
    let len = storage.len(epub_path)?;
    let key = cache_key(epub_path, len);
    let cache = cache_file(&key, "fbk");
    let marker = cache_file(&key, "don");
    if !force && storage.exists(&cache) && marker_is_current(&marker, storage) {
        return Ok(cache);
    }
    build_cache(epub_path, &key, &cache, storage)?;
    // Completion marker, written only after a full build (a build interrupted by
    // power loss or a pulled card leaves none and is rebuilt rather than read
    // back truncated). It records the cache-format version, so a firmware whose
    // format differs rebuilds this book instead of paging a stale layout.
    storage.write_file(&marker, CACHE_FORMAT.to_string().as_bytes())?;
    Ok(cache)
}

/// Decode the EPUB to a spine-ordered block-record `cache`, in two passes so the
/// whole book never sits in RAM *and* the source is read in one forward pass:
/// [`decode_sections_to_scratch`] then [`concatenate_spine_order`].
fn build_cache(
    epub_path: &str,
    key: &str,
    cache: &str,
    storage: &mut dyn Storage,
) -> Result<(), EpubError> {
    let epub = epub::Epub::open(epub_path, storage)?;
    storage.create_dir(FERRIS_DIR)?;
    storage.create_dir(CACHE_DIR)?;

    let scratch = cache_file(key, "tmp");
    let extents = decode_sections_to_scratch(&epub, &scratch, storage)?;
    concatenate_spine_order(&extents, &scratch, cache, storage)?;
    // ponytail: the scratch `<key>.tmp` is left on the card — hidden from the
    // library and overwritten on any rebuild. Add a Storage::delete if the
    // few-hundred-KB-per-book clutter ever matters.
    Ok(())
}

/// Pass 1: decode every spine section in on-disk order
/// ([`epub::Epub::file_order`]) into the `scratch` file, returning each spine
/// section's `(start, len)` byte extent within it. Reading forward keeps the
/// device's SD seeks cheap — a scattered spine would otherwise cost an
/// O(offset) FAT walk per section, minutes on a big book.
fn decode_sections_to_scratch(
    epub: &epub::Epub,
    scratch: &str,
    storage: &mut dyn Storage,
) -> Result<alloc::vec::Vec<(u64, u64)>, EpubError> {
    let count = epub.section_count();
    // (start, len) of each spine section within the scratch file. Fallibly
    // allocated (with everything below) so an oversized book becomes a notice,
    // not an OOM panic.
    let mut extents: alloc::vec::Vec<(u64, u64)> = alloc::vec::Vec::new();
    extents
        .try_reserve_exact(count)
        .map_err(|_| EpubError::OutOfMemory)?;
    extents.resize(count, (0u64, 0u64));

    // A reused buffer for the block records a section decodes to, flushed to the
    // scratch file every `FLUSH_BYTES`. Reserved up front only to spare repeated
    // small grows — OOM-safety comes from the record encoder itself, which
    // `try_reserve`s each record and reports failure via the emitter.
    let mut scratch_writer = CacheWriter::new(scratch);
    let mut records: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    records
        .try_reserve(RECORD_CAPACITY)
        .map_err(|_| EpubError::OutOfMemory)?;
    let mut pos = 0u64;
    for idx in epub.file_order() {
        let start = pos;
        let mut section = epub.section_text(idx, storage)?;
        loop {
            let more = section.pump(storage, &mut records)?;
            if records.len() >= FLUSH_BYTES {
                pos += records.len() as u64;
                scratch_writer.write_bytes(&records, storage)?;
                records.clear();
            }
            if !more {
                break;
            }
        }
        pos += records.len() as u64;
        scratch_writer.write_bytes(&records, storage)?;
        records.clear();
        extents[idx] = (start, pos - start);
    }
    scratch_writer.finish(storage)?;
    Ok(extents)
}

/// Pass 2: concatenate the decoded sections in spine (reading) order into
/// `cache`, reading each `extents` entry back out of the `scratch` file. No
/// separator is needed between sections — each section's records are whole
/// blocks, and a section's last block ends its paragraph, so the paginator
/// already spaces them apart.
fn concatenate_spine_order(
    extents: &[(u64, u64)],
    scratch: &str,
    cache: &str,
    storage: &mut dyn Storage,
) -> Result<(), EpubError> {
    let mut cache_writer = CacheWriter::new(cache);
    let mut buf: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    buf.try_reserve_exact(FLUSH_BYTES)
        .map_err(|_| EpubError::OutOfMemory)?;
    buf.resize(FLUSH_BYTES, 0);
    for &(start, len) in extents {
        let mut off = start;
        let mut left = len;
        while left > 0 {
            let want = left.min(buf.len() as u64) as usize;
            let read = storage.read_at(scratch, off, &mut buf[..want])?;
            if read == 0 {
                break; // scratch truncated unexpectedly; stop this section
            }
            cache_writer.write_bytes(&buf[..read], storage)?;
            off += read as u64;
            left -= read as u64;
        }
    }
    cache_writer.finish(storage)?;
    Ok(())
}

/// How many record bytes to accumulate before flushing to storage. Small on
/// purpose: it shares the heap with the ~44 KB DEFLATE window during a build.
const FLUSH_BYTES: usize = 8192;

/// Capacity reserved up front for the pass-1 record buffer — a churn hint, not a
/// bound: the buffer flushes near `FLUSH_BYTES`, so two flushes' worth easily
/// covers a pump's output, and the record encoder `try_reserve`s anything beyond
/// it rather than reallocating blindly, so exceeding it can't OOM-panic.
const RECORD_CAPACITY: usize = 2 * FLUSH_BYTES;

/// Appends decoded text to the cache in chunks. The first write truncates (or
/// creates) the file, so a stale partial cache from a failed build is replaced;
/// the rest append.
struct CacheWriter<'a> {
    path: &'a str,
    started: bool,
}

impl<'a> CacheWriter<'a> {
    fn new(path: &'a str) -> Self {
        Self {
            path,
            started: false,
        }
    }

    fn write_bytes(&mut self, bytes: &[u8], storage: &mut dyn Storage) -> Result<(), StorageError> {
        if bytes.is_empty() {
            return Ok(());
        }
        // The first write truncates/creates (replacing a stale partial build);
        // the rest append.
        if self.started {
            storage.append_file(self.path, bytes)
        } else {
            self.started = true;
            storage.write_file(self.path, bytes)
        }
    }

    /// Guarantee the cache file exists, even for a book with no text.
    fn finish(&mut self, storage: &mut dyn Storage) -> Result<(), StorageError> {
        if !self.started {
            self.started = true;
            storage.write_file(self.path, b"")?;
        }
        Ok(())
    }
}

/// The cache file path for `key` with extension `ext`.
fn cache_file(key: &str, ext: &str) -> String {
    let mut s = String::from(CACHE_DIR);
    s.push('/');
    s.push_str(key);
    s.push('.');
    s.push_str(ext);
    s
}

/// The cache-format version, recorded in each cache's completion marker. A build
/// stamps the current value; [`marker_is_current`] rebuilds any cache whose
/// stamp differs, so a firmware with a newer (or older) block format regenerates
/// the book rather than paging a layout it can't read. Bump on any incompatible
/// change to the block format.
const CACHE_FORMAT: u8 = 1;

/// Whether the cache guarded by `marker` was built by this firmware's format.
/// A missing, unreadable, or differently-versioned marker means "not current" —
/// the caller then rebuilds. (An interrupted build leaves no marker at all.)
fn marker_is_current(marker: &str, storage: &mut dyn Storage) -> bool {
    let mut buf = [0u8; MARKER_CAP];
    let Ok(n) = storage.read_file(marker, &mut buf) else {
        return false;
    };
    core::str::from_utf8(&buf[..n])
        .ok()
        .and_then(|s| s.trim().parse::<u8>().ok())
        == Some(CACHE_FORMAT)
}

/// Upper bound on the marker's size — it holds only a small version number.
const MARKER_CAP: usize = 16;

/// An 8-hex-char cache key from the EPUB's path and length — 8.3-clean for the
/// SD FAT filesystem (like the firmware's other `/ferris/…` files). The length
/// guards against a different file swapped in under the same name. (The
/// cache-format version is handled separately, by the marker — see
/// [`CACHE_FORMAT`] — so a format bump reuses the same file rather than
/// orphaning a hash-named one.)
///
/// ponytail: 32-bit FNV over path+len. Collisions are astronomically unlikely
/// for a personal library; widen the key if a huge shared library ever needs
/// it, and add a content sample if same-length edits must invalidate.
fn cache_key(path: &str, len: u64) -> String {
    let mut hash: u32 = 0x811c_9dc5; // FNV-1a offset basis
    let mix = |byte: u8, h: &mut u32| {
        *h ^= byte as u32;
        *h = h.wrapping_mul(0x0100_0193);
    };
    for byte in path.bytes() {
        mix(byte, &mut hash);
    }
    for byte in len.to_le_bytes() {
        mix(byte, &mut hash);
    }
    let mut key = String::new();
    for shift in (0..8).rev() {
        let nibble = (hash >> (shift * 4)) & 0xf;
        key.push(char::from_digit(nibble, 16).expect("nibble is < 16"));
    }
    key
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::{String, ToString};

    use super::*;
    use crate::doc::structured::StructuredDocument;
    use crate::doc::Document;
    use crate::test_support::MemStorage;

    /// A real EPUB fixture with two spine sections.
    fn sample_epub() -> std::vec::Vec<u8> {
        epub::tests::build_epub(&[
            (
                "one",
                "<h1>Chapter One</h1><p>The first paragraph of text.</p>",
            ),
            ("two", "<p>The second chapter, with an &amp; entity.</p>"),
        ])
    }

    /// Page the block cache back to a single string of its block texts.
    fn decoded(storage: &mut MemStorage, cache: &str) -> String {
        let mut doc = StructuredDocument::new(cache.to_string());
        let mut out = String::new();
        let mut at = 0u64;
        let mut buf = std::vec![0u8; 8192];
        while let Some(read) = doc.block_at(at, storage, &mut buf).expect("decode") {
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
    fn builds_a_block_cache_and_reuses_it() {
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &sample_epub());

        let cache = open_epub("/book.epub", &mut storage, false).expect("build cache");
        let text = decoded(&mut storage, &cache);
        assert!(text.contains("Chapter One"), "decoded text: {text:?}");
        assert!(text.contains("The second chapter, with an & entity."));

        // A second open finds the completion marker and returns the same path
        // without rebuilding. Prove "no rebuild" by tampering with the cache: a
        // reuse leaves the sentinel intact, a rebuild would overwrite it.
        storage.seed(&cache, b"SENTINEL");
        let again = open_epub("/book.epub", &mut storage, false).expect("reuse cache");
        assert_eq!(again, cache);
        assert_eq!(
            storage.files.get(&cache).map(|b| b.as_slice()),
            Some(&b"SENTINEL"[..])
        );
    }

    #[test]
    fn force_rebuilds_even_a_current_cache() {
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &sample_epub());
        let cache = open_epub("/book.epub", &mut storage, false).expect("build cache");

        // A current, reusable cache (marker stamped, file present) — tampered so
        // a rebuild is observable. `force` (the disable-cache setting) must
        // re-decode it anyway.
        storage.seed(&cache, b"SENTINEL");
        let again = open_epub("/book.epub", &mut storage, true).expect("forced rebuild");
        assert_eq!(again, cache);
        let text = decoded(&mut storage, &cache);
        assert!(
            text.contains("Chapter One"),
            "force must re-decode: {text:?}"
        );
    }

    #[test]
    fn a_stale_marker_version_forces_a_rebuild() {
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &sample_epub());
        let cache = open_epub("/book.epub", &mut storage, false).expect("build cache");
        let marker = cache.replace(".fbk", ".don");

        // A cache left by a different firmware format: stamp the marker with an
        // unrecognised version and clobber the cache so a rebuild is observable.
        storage.seed(&marker, b"99");
        storage.seed(&cache, b"STALE");

        let again = open_epub("/book.epub", &mut storage, false).expect("rebuild");
        assert_eq!(again, cache);
        // Rebuilt at the same path: real blocks decode again, not "STALE".
        let text = decoded(&mut storage, &cache);
        assert!(text.contains("Chapter One"), "must rebuild: {text:?}");
        // ...and the marker is re-stamped with the current version.
        assert_eq!(
            storage.files.get(&marker).map(|b| b.as_slice()),
            Some(&b"1"[..])
        );
    }

    #[test]
    fn a_broken_epub_errors_and_writes_no_marker() {
        let mut storage = MemStorage::default();
        storage.seed("/bad.epub", b"not an epub");
        assert!(open_epub("/bad.epub", &mut storage, false).is_err());
        // No completion marker for a failed build.
        assert!(storage.files.keys().all(|k| !k.ends_with(".don")));
    }
}
