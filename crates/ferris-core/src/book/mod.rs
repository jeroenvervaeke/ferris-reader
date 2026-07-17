//! Turning book files into the block records the reader pages.
//!
//! The reader understands one thing: a [`Document`](crate::doc::Document) — a
//! stream of blocks it pages one at a time, never holding a whole book in RAM.
//! A `.txt` is one such document; this module is the bridge for richer formats —
//! currently EPUB — decoding a book into a structured block cache on storage
//! ([`crate::doc::structured`]), which the reader pages through a
//! [`SectionedDocument`](crate::doc::structured::SectionedDocument).
//!
//! **Incremental & resumable.** The cache is one file *per spine section*
//! (`<CACHE_DIR>/<key>/N.fbk`), built in spine order. [`open_epub`] decodes just
//! the first section (a page's worth) and hands back a [`Builder`] for the rest;
//! the reader drives [`Builder::step`] one bounded slice at a time in the
//! background while the user reads, so the first page appears without waiting for
//! the whole book. A per-section file is atomic (rewritten whole), so closing
//! mid-decode simply stops — the next open resumes from the completion marker's
//! section count, re-decoding at most the one section that was in flight.
//!
//! All parsing (ZIP, XHTML, the OPF spine) lives here and in [`epub`]; rendering
//! stays entirely in the reader, which is unaware EPUB exists.

mod epub;
pub mod pagemap;

use alloc::string::{String, ToString};

use ferris_hal::{Storage, StorageError};

use crate::state_paths::{CACHE_DIR, FERRIS_DIR};

pub use epub::{BookMeta, EpubError};

/// A prepared EPUB: where its block cache lives, plus the remaining background
/// decode work. `build` is `None` when the whole book is already cached (a
/// reused cache, or a book fully decoded during [`open_epub`]).
pub struct Prepared {
    /// Directory holding the per-section cache files (`<CACHE_DIR>/<key>`).
    pub cache_dir: String,
    /// The completion marker (`<CACHE_DIR>/<key>.don`), recording how many
    /// sections are decoded.
    pub marker: String,
    /// Resumable decoder for the not-yet-cached sections, or `None` if complete.
    pub build: Option<Builder>,
    /// Title/author from the OPF metadata — also persisted as the `.met`
    /// sidecar so list screens can label the book without opening it.
    pub meta: BookMeta,
}

/// Prepare the EPUB at `epub_path` for reading: reuse a complete cache, resume a
/// partial one, or start a fresh build — decoding just the first section so the
/// reader can show a page at once. `force` (the "disable cache" debug setting)
/// ignores any existing cache and re-decodes from the start.
pub fn open_epub(
    epub_path: &str,
    storage: &mut dyn Storage,
    force: bool,
) -> Result<Prepared, EpubError> {
    let len = storage.len(epub_path)?;
    let key = cache_key(epub_path, len);
    let dir = cache_dir(&key);
    let marker = cache_file(&key, "don");
    let met = cache_file(&key, "met");

    let marker_state = if force {
        None
    } else {
        read_marker(&marker, storage)
    };
    // Fully-cached fast path: reuse without decoding anything. The metadata
    // sidecar normally already exists (written when the cache was built); a
    // cache from firmware that predates it is backfilled here with a
    // metadata-only parse — best-effort, never a reason to fail the open.
    if let Some(m) = &marker_state {
        if m.complete >= m.total {
            let meta = read_meta_file(&met, storage).unwrap_or_else(|| {
                // Only a successful parse is recorded: a transient read error
                // must not cache "no metadata" forever — leaving the sidecar
                // missing retries on the next open instead.
                match epub::read_meta(epub_path, storage) {
                    Ok(meta) => {
                        let _ = write_meta_file(&met, &meta, storage);
                        meta
                    }
                    Err(_) => BookMeta::default(),
                }
            });
            return Ok(Prepared {
                cache_dir: dir,
                marker,
                build: None,
                meta,
            });
        }
    }
    let resume_from = marker_state.map_or(0, |m| m.complete);

    let epub = epub::Epub::open(epub_path, storage)?;
    let meta = epub.meta().clone();
    let total = epub.section_count();
    storage.create_dir(FERRIS_DIR)?;
    storage.create_dir(CACHE_DIR)?;
    storage.create_dir(&dir)?;
    // Persist the sidecar with the cache it belongs to. Best-effort (a failed
    // write only costs list labels); `force` — the decoder-iteration debug
    // toggle — rewrites it so metadata-parse changes show up too.
    if force || read_meta_file(&met, storage).is_none() {
        let _ = write_meta_file(&met, &meta, storage);
    }

    let resume_from = resume_from.min(total);
    if resume_from >= total {
        // Nothing to decode (an empty book): record completion so later opens
        // take the fast path.
        write_marker(&marker, total, total, storage)?;
        return Ok(Prepared {
            cache_dir: dir,
            marker,
            build: None,
            meta,
        });
    }

    let mut builder = Builder::new(epub, dir.clone(), marker.clone(), total, resume_from)?;
    // A fresh open decodes just enough for the first page (the first flush), so
    // the reader shows content at once even when the first section is one big
    // chapter — the rest, including the rest of that section, streams in the
    // background as a pageable frontier. A resume leaves sections
    // `0..resume_from` already cached (the saved place is within them).
    if resume_from == 0 {
        builder.decode_first_page(storage)?;
    }
    let build = (!builder.is_finished()).then_some(builder);
    Ok(Prepared {
        cache_dir: dir,
        marker,
        build,
        meta,
    })
}

/// The persisted metadata for the book at `path`, if its cache has a sidecar —
/// a cheap read that never opens the archive, for list screens labelling many
/// books at once. `None` for a book never opened (or a non-EPUB).
pub fn book_meta(path: &str, storage: &mut dyn Storage) -> Option<BookMeta> {
    let len = storage.len(path).ok()?;
    read_meta_file(&cache_file(&cache_key(path, len), "met"), storage)
}

/// One bounded outcome of [`Builder::step`].
#[derive(Debug, Clone, Copy)]
pub struct Step {
    /// This step wrote content bytes to a section file (a flush). Used on open to
    /// decode just far enough for the first page of *content* — an empty section
    /// (e.g. an image-only cover) does not count, so the reader never opens on a
    /// blank page.
    pub revealed: bool,
    /// The whole book is now decoded (no more work).
    pub finished: bool,
}

/// A resumable EPUB decoder: streams spine sections to per-section cache files,
/// one bounded slice ([`step`](Builder::step)) at a time, so the shell can
/// interleave it with the UI. Cheap to hold; drop it to stop decoding.
pub struct Builder {
    epub: epub::Epub,
    dir: String,
    marker: String,
    total: usize,
    /// Next spine section to decode; equals the number already fully cached.
    next: usize,
    section: Option<epub::SectionText>,
    /// Whether the current section's file has been created (truncating any
    /// leftover partial) — the first write truncates, the rest append.
    section_written: bool,
    records: alloc::vec::Vec<u8>,
}

impl Builder {
    fn new(
        epub: epub::Epub,
        dir: String,
        marker: String,
        total: usize,
        next: usize,
    ) -> Result<Self, EpubError> {
        let mut records = alloc::vec::Vec::new();
        records
            .try_reserve(RECORD_CAPACITY)
            .map_err(|_| EpubError::OutOfMemory)?;
        Ok(Self {
            epub,
            dir,
            marker,
            total,
            next,
            section: None,
            section_written: false,
            records,
        })
    }

    /// Whether all spine sections are decoded.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.next >= self.total
    }

    /// Decode progress as `(sections cached, total sections)` — the reader turns
    /// it into a "Decoding N%" hint so a large book's slow first decode reads as
    /// working rather than frozen. Granular to a spine section (chapter), so it
    /// steps as each finishes.
    #[must_use]
    pub fn progress(&self) -> (usize, usize) {
        (self.next, self.total)
    }

    /// Advance the decode by one bounded slice (one inflate block). Completing a
    /// section writes its cache file and bumps the marker *after* the bytes are
    /// durable, so the marker never over-counts.
    pub fn step(&mut self, storage: &mut dyn Storage) -> Result<Step, EpubError> {
        if self.next >= self.total {
            return Ok(Step {
                revealed: false,
                finished: true,
            });
        }
        let section = if let Some(section) = self.section.as_mut() {
            section
        } else {
            let fresh = self.epub.section_text(self.next, storage)?;
            self.section_written = false;
            self.section.insert(fresh)
        };
        let more = section.pump(storage, &mut self.records)?;
        let mut revealed = false;
        if self.records.len() >= FLUSH_BYTES {
            revealed |= self.flush_records(storage)?;
        }
        if more {
            return Ok(Step {
                revealed,
                finished: false,
            });
        }
        // Section done: flush its tail, guarantee its file exists, advance, and
        // only then commit the marker (bytes before count). `revealed` tracks
        // whether *content* was written, so an empty section (an image-only
        // cover, say) doesn't count as the first page — the eager open keeps
        // going until there is something to read.
        revealed |= self.flush_records(storage)?;
        if !self.section_written {
            storage.write_file(&section_file(&self.dir, self.next), b"")?;
            self.section_written = true;
        }
        self.section = None;
        self.next += 1;
        write_marker(&self.marker, self.next, self.total, storage)?;
        Ok(Step {
            revealed,
            finished: self.next >= self.total,
        })
    }

    /// Drive [`step`](Builder::step) until the first content is readable — the
    /// first flush of the first section (several pages' worth), or the whole book
    /// if it is tiny. Used on open so the reader shows a page at once regardless
    /// of how the book is split into sections.
    fn decode_first_page(&mut self, storage: &mut dyn Storage) -> Result<(), EpubError> {
        loop {
            let step = self.step(storage)?;
            if step.revealed || step.finished {
                return Ok(());
            }
        }
    }

    /// Write the buffered records to the current section's file: the first write
    /// truncates (replacing any leftover partial from an interrupted build), the
    /// rest append. Returns whether anything was written (so the caller knows the
    /// section file — the reader's decoded frontier — grew).
    fn flush_records(&mut self, storage: &mut dyn Storage) -> Result<bool, EpubError> {
        if self.records.is_empty() {
            return Ok(false);
        }
        let path = section_file(&self.dir, self.next);
        if self.section_written {
            storage.append_file(&path, &self.records)?;
        } else {
            storage.write_file(&path, &self.records)?;
            self.section_written = true;
        }
        self.records.clear();
        Ok(true)
    }
}

// A `Builder` must be `Send`: it lives inside the reader activity, which the
// pager requires to be `Send` (so the emulator can drive the app from threads).
const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<Builder>();
};

/// How many record bytes to accumulate before flushing to a section file. Small
/// on purpose: it shares the heap with the ~44 KB DEFLATE window during a build.
const FLUSH_BYTES: usize = 8192;

/// Capacity reserved up front for the record buffer — a churn hint, not a bound:
/// the buffer flushes near `FLUSH_BYTES`, and the record encoder `try_reserve`s
/// anything beyond it rather than reallocating blindly, so exceeding it can't
/// OOM-panic.
const RECORD_CAPACITY: usize = 2 * FLUSH_BYTES;

/// The cache-format version, recorded in each cache's marker. Bump on any
/// incompatible change to the on-disk block format or the cache layout, so old
/// caches miss and rebuild. (v1 was a single flat `.fbk`; v2 is per-section
/// files under `<CACHE_DIR>/<key>/`; v3 emits styled inline runs — a v2 cache is
/// all-plain and must rebuild to show emphasis; v4 resolves CSS class / inline
/// `style` emphasis, so a v3 cache — which saw only semantic `<b>`/`<i>` tags —
/// must rebuild to pick up class-styled bold/italic.)
const CACHE_FORMAT: u8 = 4;

/// Upper bound on the marker's size — it holds `"<format> <complete> <total>"`,
/// three small integers.
const MARKER_CAP: usize = 32;

/// The number of fully-cached spine sections recorded in `marker`, or 0 if the
/// marker is missing, unreadable, or from an incompatible format. Shared with
/// [`SectionedDocument`](crate::doc::structured::SectionedDocument), which reads
/// it to learn how far a background build has progressed.
pub(crate) fn cached_section_count(marker: &str, storage: &mut dyn Storage) -> usize {
    read_marker(marker, storage).map_or(0, |m| m.complete)
}

/// The cache file path for section `index` within `dir` (`<dir>/<index>.fbk`).
/// Shared with the reader/document so both agree on the layout.
pub(crate) fn section_file(dir: &str, index: usize) -> String {
    let mut s = String::from(dir);
    s.push('/');
    s.push_str(&index.to_string());
    s.push_str(".fbk");
    s
}

/// Byte cap for the metadata sidecar read: two lines, each bounded by the OPF
/// parser's capture limit (256 bytes) — anything longer is foreign garbage.
const META_FILE_CAP: usize = 600;

/// Parse the metadata sidecar (`"<title>\n<author>\n"`, a blank line = none).
/// `None` when the file is missing or unreadable — the caller then backfills
/// it. A book with no declared metadata still has a (blank) sidecar, so its
/// absence always means "never extracted", never "nothing to extract".
fn read_meta_file(path: &str, storage: &mut dyn Storage) -> Option<BookMeta> {
    let mut buf = [0u8; META_FILE_CAP];
    let n = storage.read_file(path, &mut buf).ok()?;
    let text = core::str::from_utf8(buf.get(..n)?).ok()?;
    let mut lines = text.lines();
    let mut field = || {
        lines
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    };
    Some(BookMeta {
        title: field(),
        author: field(),
    })
}

/// Write the metadata sidecar next to the completion marker. Best-effort at
/// the call sites: a failed write only costs list labels, never the open.
fn write_meta_file(
    path: &str,
    meta: &BookMeta,
    storage: &mut dyn Storage,
) -> Result<(), StorageError> {
    let mut body = String::from(meta.title.as_deref().unwrap_or(""));
    body.push('\n');
    body.push_str(meta.author.as_deref().unwrap_or(""));
    body.push('\n');
    storage.write_file(path, body.as_bytes())
}

/// The completion marker's counts.
#[derive(Clone, Copy)]
struct MarkerState {
    complete: usize,
    total: usize,
}

/// Parse the marker (`"<format> <complete> <total>"`). `None` if missing,
/// unreadable, malformed, or written by a different [`CACHE_FORMAT`] — the
/// caller then rebuilds.
fn read_marker(marker: &str, storage: &mut dyn Storage) -> Option<MarkerState> {
    let mut buf = [0u8; MARKER_CAP];
    let n = storage.read_file(marker, &mut buf).ok()?;
    let text = core::str::from_utf8(buf.get(..n).unwrap_or(&[])).ok()?;
    let mut parts = text.split_whitespace();
    let format: u8 = parts.next()?.parse().ok()?;
    if format != CACHE_FORMAT {
        return None;
    }
    let complete: usize = parts.next()?.parse().ok()?;
    let total: usize = parts.next()?.parse().ok()?;
    Some(MarkerState { complete, total })
}

/// Stamp the marker with the current format and section counts.
fn write_marker(
    marker: &str,
    complete: usize,
    total: usize,
    storage: &mut dyn Storage,
) -> Result<(), StorageError> {
    let mut body = CACHE_FORMAT.to_string();
    body.push(' ');
    body.push_str(&complete.to_string());
    body.push(' ');
    body.push_str(&total.to_string());
    storage.write_file(marker, body.as_bytes())
}

/// The per-book cache directory (`<CACHE_DIR>/<key>`).
fn cache_dir(key: &str) -> String {
    let mut s = String::from(CACHE_DIR);
    s.push('/');
    s.push_str(key);
    s
}

/// A cache file path directly under [`CACHE_DIR`] (`<CACHE_DIR>/<key>.<ext>`) —
/// used for the marker.
fn cache_file(key: &str, ext: &str) -> String {
    let mut s = String::from(CACHE_DIR);
    s.push('/');
    s.push_str(key);
    s.push('.');
    s.push_str(ext);
    s
}

/// An 8-hex-char cache key from the EPUB's path and length — 8.3-clean for the
/// SD FAT filesystem. The length guards against a different file swapped in
/// under the same name. (The cache-format version lives in the marker — see
/// [`CACHE_FORMAT`].)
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
        // `nibble` is masked to 0..16, so `from_digit` always succeeds; the
        // fallback keeps it panic-free without an `expect`.
        key.push(char::from_digit(nibble, 16).unwrap_or('0'));
    }
    key
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::String;

    use super::*;
    use crate::doc::structured::SectionedDocument;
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

    /// Drive a prepared build to completion (the "read until the whole book is
    /// decoded" path).
    fn drain(prepared: &mut Prepared, storage: &mut MemStorage) {
        if let Some(builder) = &mut prepared.build {
            while !builder.is_finished() {
                builder.step(storage).expect("step");
            }
        }
        prepared.build = None;
    }

    /// Page the whole (decoded-so-far) cache back to a single string of block
    /// texts, one block per line.
    fn decoded(storage: &mut MemStorage, prepared: &Prepared) -> String {
        let mut doc =
            SectionedDocument::new(prepared.cache_dir.clone(), prepared.marker.clone(), storage);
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
    fn decodes_first_section_on_open_then_the_rest_on_demand() {
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &sample_epub());

        // A fresh open decodes only section 0 (the first chapter) — enough to
        // page — and hands back a builder for the rest.
        let mut prepared = open_epub("/book.epub", &mut storage, false).expect("open");
        assert!(prepared.build.is_some(), "more sections remain to decode");
        let after_open = decoded(&mut storage, &prepared);
        assert!(
            after_open.contains("Chapter One"),
            "first section pages at once: {after_open:?}"
        );
        assert!(
            !after_open.contains("second chapter"),
            "second section not decoded yet: {after_open:?}"
        );

        // Draining the builder decodes the rest.
        drain(&mut prepared, &mut storage);
        let full = decoded(&mut storage, &prepared);
        assert!(full.contains("Chapter One"));
        assert!(full.contains("The second chapter, with an & entity."));
    }

    #[test]
    fn a_complete_cache_is_reused_without_rebuilding() {
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &sample_epub());
        let mut prepared = open_epub("/book.epub", &mut storage, false).expect("open");
        drain(&mut prepared, &mut storage);

        // Reopening a fully-decoded book needs no builder and re-reads nothing.
        let reopened = open_epub("/book.epub", &mut storage, false).expect("reopen");
        assert!(reopened.build.is_none(), "complete cache reused");
        let full = decoded(&mut storage, &reopened);
        assert!(full.contains("Chapter One"));
        assert!(full.contains("The second chapter, with an & entity."));
    }

    #[test]
    fn a_reopen_resumes_from_the_marker_without_re_decoding_done_sections() {
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &sample_epub());

        // Open + decode section 0 only (leave the builder mid-book), then "close"
        // by dropping the prepared build.
        let prepared = open_epub("/book.epub", &mut storage, false).expect("open");
        assert!(prepared.build.is_some());
        let section0_path = section_file(&prepared.cache_dir, 0);
        let section0_before = storage
            .files
            .get(&section0_path)
            .cloned()
            .expect("section 0");
        drop(prepared); // close mid-decode

        // Reopen: resumes from the marker (section 1), leaving section 0 untouched.
        let mut reopened = open_epub("/book.epub", &mut storage, false).expect("reopen");
        assert!(reopened.build.is_some(), "still has section 1 to decode");
        assert_eq!(
            storage.files.get(&section0_path),
            Some(&section0_before),
            "resume must not re-decode an already-cached section"
        );
        drain(&mut reopened, &mut storage);
        let full = decoded(&mut storage, &reopened);
        assert!(full.contains("Chapter One"));
        assert!(full.contains("The second chapter, with an & entity."));
    }

    #[test]
    fn force_re_decodes_from_the_start() {
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &sample_epub());
        let mut prepared = open_epub("/book.epub", &mut storage, false).expect("open");
        drain(&mut prepared, &mut storage);

        // `force` ignores the complete cache and rebuilds from section 0.
        let mut forced = open_epub("/book.epub", &mut storage, true).expect("forced");
        assert!(forced.build.is_some(), "force re-decodes, so work remains");
        drain(&mut forced, &mut storage);
        let full = decoded(&mut storage, &forced);
        assert!(full.contains("Chapter One"));
    }

    #[test]
    fn a_stale_format_marker_forces_a_fresh_build() {
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &sample_epub());
        let marker = cache_file(
            &cache_key("/book.epub", storage.len("/book.epub").unwrap()),
            "don",
        );
        // A marker from an older cache format (v1 stored just the version).
        storage.seed(&marker, b"1");

        let mut prepared = open_epub("/book.epub", &mut storage, false).expect("open");
        // Rebuilt from scratch: builder present, marker re-stamped at the current
        // format.
        assert!(prepared.build.is_some());
        drain(&mut prepared, &mut storage);
        assert!(decoded(&mut storage, &prepared).contains("Chapter One"));
        let restamped = storage.files.get(&marker).expect("marker");
        assert!(
            restamped.starts_with(b"4 "),
            "marker re-stamped at v4: {restamped:?}"
        );
    }

    #[test]
    fn the_in_flight_section_is_pageable_before_it_finishes() {
        // A tiny cover section, then a large body section that needs several
        // flushes to decode — so the reader can page into it while it is still
        // decoding (the "second page after the cover" case).
        let mut storage = MemStorage::default();
        let big = std::format!("<p>{}</p>", "Frontier sentence. ".repeat(2000));
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub(&[("cover", "<p>Cover page.</p>"), ("body", &big)]),
        );

        let mut prepared = open_epub("/book.epub", &mut storage, false).expect("open");
        let builder = prepared
            .build
            .as_mut()
            .expect("body section still to decode");
        // Flush the first part of the in-flight body section.
        loop {
            let step = builder.step(&mut storage).expect("step");
            if step.revealed {
                break;
            }
        }
        // The big body section is nowhere near finished after one flush.
        assert!(!prepared.build.as_ref().unwrap().is_finished());

        // The partially-written body section is already pageable — its decoded
        // prefix shows without waiting for the whole section.
        let text = decoded(&mut storage, &prepared);
        assert!(text.contains("Cover page."), "{text:.40?}");
        assert!(
            text.contains("Frontier sentence"),
            "the in-flight section's decoded prefix must page: {text:.60?}"
        );
    }

    #[test]
    fn an_empty_first_section_is_skipped_so_the_first_page_has_content() {
        // An image-only cover decodes to an empty section; the eager open must
        // skip past it and decode into the first section that has text, so the
        // reader never opens on a blank "· Decoding… ·" page.
        let mut storage = MemStorage::default();
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub(&[
                ("cover", ""),
                ("body", "<p>Real reading content here.</p>"),
            ]),
        );
        let prepared = open_epub("/book.epub", &mut storage, false).expect("open");
        let text = decoded(&mut storage, &prepared);
        assert!(
            text.contains("Real reading content here."),
            "open must decode past the empty cover: {text:?}"
        );
    }

    #[test]
    fn handles_an_empty_middle_section() {
        // A section whose XHTML has no prose decodes to an empty section file;
        // paging must cross it seamlessly (the SectionedDocument skips it).
        let mut storage = MemStorage::default();
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub(&[
                ("one", "<p>Alpha.</p>"),
                ("two", ""),
                ("three", "<p>Gamma.</p>"),
            ]),
        );
        let mut prepared = open_epub("/book.epub", &mut storage, false).expect("open");
        drain(&mut prepared, &mut storage);
        // The empty section's file exists but is zero bytes.
        let empty = section_file(&prepared.cache_dir, 1);
        assert_eq!(storage.files.get(&empty).map(|bytes| bytes.len()), Some(0));
        let text = decoded(&mut storage, &prepared);
        assert!(text.contains("Alpha."), "{text:?}");
        assert!(text.contains("Gamma."), "{text:?}");
    }

    #[test]
    fn a_broken_epub_errors_and_writes_no_marker() {
        let mut storage = MemStorage::default();
        storage.seed("/bad.epub", b"not an epub");
        assert!(open_epub("/bad.epub", &mut storage, false).is_err());
        assert!(storage.files.keys().all(|k| !k.ends_with(".don")));
    }

    /// A titled EPUB fixture and its sidecar path on storage.
    fn seed_titled_epub(storage: &mut MemStorage) -> String {
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_titled(
                "The Sidecar Papers",
                "Ann Author",
                &[("s", "<p>Some body text.</p>")],
            ),
        );
        let len = storage.len("/book.epub").expect("len");
        cache_file(&cache_key("/book.epub", len), "met")
    }

    #[test]
    fn open_carries_the_metadata_and_writes_the_sidecar() {
        let mut storage = MemStorage::default();
        let met = seed_titled_epub(&mut storage);

        let prepared = open_epub("/book.epub", &mut storage, false).expect("open");
        assert_eq!(prepared.meta.title.as_deref(), Some("The Sidecar Papers"));
        assert_eq!(prepared.meta.author.as_deref(), Some("Ann Author"));
        assert_eq!(
            storage.files.get(&met).map(|v| v.as_slice()),
            Some(b"The Sidecar Papers\nAnn Author\n".as_slice()),
            "sidecar written next to the marker"
        );
    }

    #[test]
    fn a_complete_cache_serves_meta_from_the_sidecar_without_the_archive() {
        let mut storage = MemStorage::default();
        seed_titled_epub(&mut storage);
        let mut prepared = open_epub("/book.epub", &mut storage, false).expect("open");
        drain(&mut prepared, &mut storage);

        // Clobber the EPUB (same length, so the cache key still matches): a
        // fast-path reopen must not touch the archive, only the sidecar.
        let len = storage.len("/book.epub").expect("len") as usize;
        storage.seed("/book.epub", &std::vec![0u8; len]);
        let reopened = open_epub("/book.epub", &mut storage, false).expect("reopen");
        assert!(reopened.build.is_none(), "complete cache reused");
        assert_eq!(reopened.meta.title.as_deref(), Some("The Sidecar Papers"));
        assert_eq!(reopened.meta.author.as_deref(), Some("Ann Author"));
    }

    #[test]
    fn a_missing_sidecar_on_a_complete_cache_is_backfilled() {
        let mut storage = MemStorage::default();
        let met = seed_titled_epub(&mut storage);
        let mut prepared = open_epub("/book.epub", &mut storage, false).expect("open");
        drain(&mut prepared, &mut storage);
        // A cache built by firmware that predates the sidecar.
        storage.files.remove(&met);

        let reopened = open_epub("/book.epub", &mut storage, false).expect("reopen");
        assert!(reopened.build.is_none(), "cache still complete");
        assert_eq!(
            reopened.meta.title.as_deref(),
            Some("The Sidecar Papers"),
            "metadata re-parsed from the archive"
        );
        assert!(storage.files.contains_key(&met), "sidecar backfilled");
    }

    #[test]
    fn a_failed_backfill_parse_leaves_the_sidecar_missing_for_a_retry() {
        let mut storage = MemStorage::default();
        let met = seed_titled_epub(&mut storage);
        let original = storage.files.get("/book.epub").cloned().expect("epub");
        let mut prepared = open_epub("/book.epub", &mut storage, false).expect("open");
        drain(&mut prepared, &mut storage);
        storage.files.remove(&met);

        // The backfill parse fails (the archive is garbage of the same
        // length): the open still succeeds, but no blank sidecar is cached —
        // "no metadata" must never be recorded from a failed read.
        storage.seed("/book.epub", &std::vec![0u8; original.len()]);
        let reopened = open_epub("/book.epub", &mut storage, false).expect("reopen");
        assert!(reopened.build.is_none(), "cache still complete");
        assert_eq!(reopened.meta, BookMeta::default());
        assert!(
            !storage.files.contains_key(&met),
            "a failed parse must not cache a blank sidecar"
        );

        // Once the archive reads again, the next open backfills for real.
        storage.seed("/book.epub", &original);
        let healed = open_epub("/book.epub", &mut storage, false).expect("heal");
        assert_eq!(healed.meta.title.as_deref(), Some("The Sidecar Papers"));
        assert!(storage.files.contains_key(&met), "sidecar backfilled");
    }

    #[test]
    fn a_book_without_metadata_writes_a_blank_sidecar() {
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &sample_epub());
        let len = storage.len("/book.epub").expect("len");
        let met = cache_file(&cache_key("/book.epub", len), "met");

        let prepared = open_epub("/book.epub", &mut storage, false).expect("open");
        assert_eq!(prepared.meta, BookMeta::default());
        assert_eq!(
            storage.files.get(&met).map(|v| v.as_slice()),
            Some(b"\n\n".as_slice()),
            "blank sidecar recorded so later opens don't re-parse"
        );
    }

    #[test]
    fn book_meta_reads_the_sidecar_and_is_none_before_any_open() {
        let mut storage = MemStorage::default();
        seed_titled_epub(&mut storage);
        assert_eq!(
            book_meta("/book.epub", &mut storage),
            None,
            "no sidecar before the first open"
        );

        open_epub("/book.epub", &mut storage, false).expect("open");
        let meta = book_meta("/book.epub", &mut storage).expect("sidecar");
        assert_eq!(meta.title.as_deref(), Some("The Sidecar Papers"));
        assert_eq!(meta.author.as_deref(), Some("Ann Author"));
    }
}
