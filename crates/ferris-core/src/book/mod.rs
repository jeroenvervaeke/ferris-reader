//! Turning book files into the plain text the reader pages.
//!
//! The reader itself only understands plain text: it streams a `.txt` page by
//! page and never holds a whole book in RAM. This module is the bridge for
//! richer formats — currently EPUB — decoding a book *once* into a plain-text
//! cache file on storage, after which the reader opens that cache exactly like
//! any `.txt`.
//!
//! Two things fall out of that choice, both deliberate:
//! - **Separation.** All parsing (ZIP, XHTML, the OPF spine) lives here and in
//!   [`epub`]; rendering stays entirely in the reader, which is unaware EPUB
//!   exists.
//! - **The cache is the point.** The expensive zip+XHTML decode runs once per
//!   book, not on every page turn, and the result is random-accessible on the
//!   SD card — so resume and back-paging stay instant, on a device whose heap
//!   can't hold a single 140 KB chapter, let alone the book. This is the
//!   "book cache (`epub_<hash>/…`)" the architecture roadmap places here.

mod epub;

use alloc::string::{String, ToString};

use ferris_hal::{Storage, StorageError};

use crate::state_paths::{CACHE_DIR, FERRIS_DIR};

pub use epub::EpubError;

/// Ensure a plain-text cache exists for the EPUB at `epub_path`, returning the
/// cache file's path for the text reader to open. The cache is built on first
/// open (streaming, bounded memory); later opens find it and return at once.
pub fn open_epub_as_text(epub_path: &str, storage: &mut dyn Storage) -> Result<String, EpubError> {
    let len = storage.len(epub_path)?;
    let key = cache_key(epub_path, len);
    let cache = cache_file(&key, "txt");
    let marker = cache_file(&key, "don");
    if storage.exists(&marker) && storage.exists(&cache) {
        return Ok(cache);
    }
    build_cache(epub_path, &key, &cache, storage)?;
    // Completion marker, written only after a full build: a build interrupted
    // partway (power loss, pulled card) leaves no marker and is rebuilt next
    // time rather than read back as a silently truncated book.
    storage.write_file(&marker, len.to_string().as_bytes())?;
    Ok(cache)
}

/// Decode the EPUB to a spine-ordered plain-text `cache`, in two passes so the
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

    // Reserve `text` up front to its bounded peak (a flush happens at
    // `FLUSH_BYTES` and a single pump adds at most one output block), so the
    // streaming stripper's appends never reallocate — hence never panic —
    // mid-decode.
    let mut scratch_writer = CacheWriter::new(scratch);
    let mut text = String::new();
    text.try_reserve(TEXT_CAPACITY)
        .map_err(|_| EpubError::OutOfMemory)?;
    let mut pos = 0u64;
    for idx in epub.file_order() {
        let start = pos;
        let mut section = epub.section_text(idx, storage)?;
        loop {
            let more = section.pump(storage, &mut text)?;
            if text.len() >= FLUSH_BYTES {
                pos += text.len() as u64;
                scratch_writer.write(&text, storage)?;
                text.clear();
            }
            if !more {
                break;
            }
        }
        pos += text.len() as u64;
        scratch_writer.write(&text, storage)?;
        text.clear();
        extents[idx] = (start, pos - start);
    }
    scratch_writer.finish(storage)?;
    Ok(extents)
}

/// Pass 2: concatenate the decoded sections in spine (reading) order into
/// `cache`, reading each `extents` entry back out of the small `scratch` file,
/// with a blank line between sections so chapters don't run together.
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
        // A blank line between sections so chapters don't run together.
        cache_writer.write("\n\n", storage)?;
    }
    cache_writer.finish(storage)?;
    Ok(())
}

/// How much decoded text to accumulate before flushing to storage. Small on
/// purpose: it shares the heap with the ~44 KB DEFLATE window during a build.
const FLUSH_BYTES: usize = 8192;

/// Capacity reserved for the pass-1 text buffer. Its live size peaks at just
/// under `FLUSH_BYTES` (the buffer flushes the moment it reaches the threshold)
/// plus one decode block's appended text (a pump appends at most `OUT_CHUNK` =
/// `FLUSH_BYTES`, since stripping never grows the byte count), so two flushes'
/// worth is the tight upper bound. Reserving it up front means the stripper's
/// appends never reallocate — the reason they can't OOM mid-decode.
const TEXT_CAPACITY: usize = 2 * FLUSH_BYTES;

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

    fn write(&mut self, text: &str, storage: &mut dyn Storage) -> Result<(), StorageError> {
        self.write_bytes(text.as_bytes(), storage)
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

/// An 8-hex-char cache key from the EPUB's path and length — 8.3-clean for the
/// SD FAT filesystem (like the firmware's other `/ferris/…` files). The length
/// guards against a different file swapped in under the same name.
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

    use super::*;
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

    #[test]
    fn builds_a_text_cache_and_reuses_it() {
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &sample_epub());

        let cache = open_epub_as_text("/book.epub", &mut storage).expect("build cache");
        let bytes = storage.files.get(&cache).expect("cache file exists");
        let text = std::string::String::from_utf8(bytes.clone()).unwrap();
        assert!(text.contains("Chapter One"), "decoded text: {text:?}");
        assert!(text.contains("The second chapter, with an & entity."));

        // A second open finds the completion marker and returns the same path
        // without rebuilding. Prove "no rebuild" by tampering with the cache: a
        // reuse leaves the sentinel intact, a rebuild would overwrite it.
        storage.seed(&cache, b"SENTINEL");
        let again = open_epub_as_text("/book.epub", &mut storage).expect("reuse cache");
        assert_eq!(again, cache);
        assert_eq!(
            storage.files.get(&cache).map(|b| b.as_slice()),
            Some(&b"SENTINEL"[..])
        );
    }

    #[test]
    fn a_broken_epub_errors_and_writes_no_marker() {
        let mut storage = MemStorage::default();
        storage.seed("/bad.epub", b"not an epub");
        assert!(open_epub_as_text("/bad.epub", &mut storage).is_err());
        // No completion marker for a failed build.
        assert!(storage.files.keys().all(|k| !k.ends_with(".don")));
    }
}
