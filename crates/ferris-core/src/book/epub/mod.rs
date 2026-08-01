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
mod navigation;
mod xhtml;
mod zip;

use alloc::string::String;
use alloc::vec::Vec;

use ferris_hal::{AsyncStorage, Storage, StorageError};

use crate::doc::ImageId;

use self::css::{Emphasis, SharedEmphasis};
pub use self::navigation::{Toc, TocEntry};
use self::xhtml::{entity_span, BlockEmitter};
pub use self::zip::ZipError;
use self::zip::{Archive, EntryReader, RawEntry, RawEntryLocation};
pub(crate) use self::zip::{IN_CHUNK as ZIP_IN_CHUNK, OUT_CHUNK as ZIP_OUT_CHUNK};
use super::{image, StepState};

pub use self::xhtml::{PendingImage, DATA_HREF_PREFIX};

/// Book identity from the OPF `<metadata>` block: the Dublin Core title and
/// creator (author). A field is `None` when the book doesn't declare one — the
/// screens then fall back to the file name.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BookMeta {
    pub title: Option<String>,
    pub author: Option<String>,
}

impl BookMeta {
    /// Record a captured metadata text into `field` if it is the first
    /// non-empty one — a book may declare several creators (author,
    /// illustrator, …); the first is the primary author by convention.
    fn store(&mut self, field: MetaField, raw: &str) -> bool {
        let slot = match field {
            MetaField::Title => &mut self.title,
            MetaField::Author => &mut self.author,
        };
        if slot.is_some() {
            return true;
        }
        let Some(text) = decode_meta_text(raw) else {
            return false;
        };
        if text.is_empty() {
            return true;
        }
        *slot = Some(text);
        true
    }
}

/// A parsed EPUB: its ZIP archive and the resolved reading order as indices
/// into the archive's entry list (never the paths again — those already live in
/// the archive). Cheap to hold — the heavy per-section decode happens only while
/// a [`SectionText`] is alive.
pub struct Epub {
    archive: Archive,
    spine: Vec<SpineItem>,
    /// Paths for the rare image selected directly into the spine. Ordinary
    /// XHTML entries stay compact archive indices.
    spine_images: Vec<String>,
    /// Manifest fallbacks from unsupported image paths to formats the decoder
    /// can render. Only actual chains are retained, never the full image-heavy
    /// manifest.
    image_fallbacks: Vec<ResourceFallback>,
    /// Book-wide CSS emphasis map (which classes/elements/inline styles render
    /// bold or italic), parsed once from every stylesheet the manifest lists.
    /// Shared by section decoders, each of which keeps in-document `<style>`
    /// rules in a separate local overlay.
    emphasis: Option<SharedEmphasis>,
    /// Title/author from the OPF metadata.
    meta: BookMeta,
}

/// Fixed-size archive locator retained by a queued image decode. The archive
/// path stays owned once by [`Epub`].
#[derive(Clone, Copy)]
pub(super) struct ImageEntry(RawEntryLocation);

/// Why an EPUB could not be opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpubError {
    /// The ZIP container itself is unreadable/unsupported.
    Zip(ZipError),
    /// The EPUB structure is missing or unusable (no container, OPF, or spine).
    Malformed,
    /// A present `mimetype` entry does not contain `application/epub+zip`.
    /// Missing entries remain accepted for legacy EPUB compatibility.
    InvalidMimetype,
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
    pub async fn open(
        path: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
        pool: &mut crate::book::inflate::InflatePool,
    ) -> Result<Self, EpubError> {
        Self::open_with_image_index(path, storage, pool, true).await
    }

    pub(crate) async fn open_unindexed(
        path: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
        pool: &mut crate::book::inflate::InflatePool,
    ) -> Result<Self, EpubError> {
        Self::open_with_image_index(path, storage, pool, false).await
    }

    async fn open_with_image_index(
        path: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
        pool: &mut crate::book::inflate::InflatePool,
        index_images: bool,
    ) -> Result<Self, EpubError> {
        let mut archive = if index_images {
            Archive::open(path, storage).await?
        } else {
            Archive::open_unindexed(path, storage).await?
        };
        validate_mimetype(&archive, storage, pool).await?;

        // The container is tiny; read it whole. It names the OPF file.
        let container = archive
            .read_small(CONTAINER, SMALL_CAP, storage, pool)
            .await?;
        let opf_path = find_opf(&container).ok_or(EpubError::Malformed)?;
        if !archive.has(opf_path) {
            return Err(EpubError::Malformed);
        }

        // The OPF may be large (image-heavy manifests); stream it.
        let mut parser = OpfParser::new();
        let mut utf8 = Utf8Reassembler::new();
        archive
            .stream(opf_path, storage, pool, &mut |bytes| {
                if !utf8.feed(bytes, &mut |text| parser.push(text)) {
                    parser.out_of_memory = true;
                    return false;
                }
                true
            })
            .await?;
        utf8.finish();
        if parser.out_of_memory {
            crate::book::inflate::mark(20);
            return Err(EpubError::OutOfMemory);
        }
        let OpfDoc {
            mut items,
            idrefs,
            css_hrefs,
            meta,
            ..
        } = parser.finish().ok_or_else(|| {
            crate::book::inflate::mark(20);
            EpubError::OutOfMemory
        })?;
        collect_fallback_targets(&archive, opf_path, &mut items, storage, pool).await?;

        let base = parent_dir(opf_path);
        let (spine, spine_images) =
            resolve_spine(&mut archive, base, &items, &idrefs, storage).await?;
        if spine.is_empty() {
            return Err(EpubError::Malformed);
        }
        let image_fallbacks = resolve_image_fallbacks(base, &items)?;

        // Parse every stylesheet the manifest lists into one book-wide emphasis
        // map. A sheet that is missing, too big, or malformed is skipped (it only
        // costs some class emphasis) — never a reason to fail opening the book.
        let mut emphasis = Emphasis::default();
        for href in css_hrefs.iter().take(MAX_STYLESHEETS) {
            let name = resolve(base, href).ok_or(EpubError::OutOfMemory)?;
            let Ok(mut bytes) = archive.read_small(&name, SMALL_CAP, storage, pool).await else {
                continue;
            };
            emphasis.parse_into_bytes(&mut bytes);
            if emphasis.out_of_memory() {
                crate::book::inflate::mark(22);
                return Err(EpubError::OutOfMemory);
            }
        }

        let emphasis = if emphasis.is_empty() {
            None
        } else {
            Some(SharedEmphasis::try_new(emphasis).ok_or_else(|| {
                crate::book::inflate::mark(35);
                EpubError::OutOfMemory
            })?)
        };

        Ok(Self {
            archive,
            spine,
            spine_images,
            image_fallbacks,
            emphasis,
            meta,
        })
    }

    /// The book's OPF metadata (title/author).
    #[must_use]
    pub fn meta(&self) -> &BookMeta {
        &self.meta
    }

    #[cfg(test)]
    pub(crate) fn rule_count(&self) -> usize {
        self.emphasis.as_deref().map_or(0, Emphasis::rule_count)
    }

    /// Number of spine sections (reading-order documents).
    #[must_use]
    pub fn section_count(&self) -> usize {
        self.spine.len()
    }

    /// Begin streaming section `idx` as block records.
    pub async fn section_text(
        &self,
        idx: usize,
        storage: &mut (impl AsyncStorage + ?Sized),
        pool: &mut crate::book::inflate::InflatePool,
    ) -> Result<SectionText, EpubError> {
        let item = *self.spine.get(idx).ok_or(EpubError::Malformed)?;
        let (reader, base, image) = match item {
            SpineItem::Xhtml(entry_index) => {
                let reader = self
                    .archive
                    .open_entry_at(usize::from(entry_index), storage, pool)
                    .await?;
                let base = try_string(parent_dir(
                    self.archive
                        .entry_name(usize::from(entry_index))
                        .unwrap_or(""),
                ))
                .ok_or(EpubError::OutOfMemory)?;
                (Some(reader), base, None)
            }
            SpineItem::Image(index) => {
                let name = self
                    .spine_images
                    .get(usize::from(index))
                    .ok_or(EpubError::Malformed)?;
                (
                    None,
                    String::new(),
                    Some(try_string(name).ok_or(EpubError::OutOfMemory)?),
                )
            }
        };
        Ok(SectionText {
            reader,
            emitter: BlockEmitter::with_css(self.emphasis.clone()),
            utf8: Utf8Reassembler::new(),
            base,
            image,
            text_drained: false,
            finished: false,
        })
    }

    /// The archive entry name an image `href` (relative to a section's
    /// directory `base`) resolves to — pure string work, no storage. What the
    /// cache builder keys its per-image bookkeeping on. `None` drops only this
    /// image when the final owned name cannot be allocated.
    #[must_use]
    pub fn image_name(&self, base: &str, href: &str) -> Option<String> {
        let name = resolve(base, href)?;
        self.image_fallbacks
            .iter()
            .find(|fallback| fallback.from == name)
            .map_or(Some(name), |fallback| try_string(&fallback.to))
    }

    /// Refill the fixed-capacity binary index for one pending image batch. A
    /// batch beyond the initial 4,096 entries costs one directory walk.
    pub fn prepare_images<'a, I>(&mut self, names: I)
    where
        I: Clone + Iterator<Item = &'a str>,
    {
        let _ = self.archive.prepare_entries(names);
    }

    /// Give a large archive index back before queued pixel decoders allocate.
    pub fn release_large_image_index(&mut self) {
        self.archive.release_large_binary_index();
    }

    /// Locate `name` once for both its dimension probe and queued pixel decode.
    pub async fn image_entry(
        &mut self,
        name: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> Option<ImageEntry> {
        Some(ImageEntry(
            self.archive.raw_entry_location(name, storage).await.ok()?,
        ))
    }

    /// Turn a retained locator into the decoder's streaming source.
    pub fn image_source(&self, entry: ImageEntry) -> Option<image::Source> {
        let path = try_string(self.archive.path())?;
        // Either way the decoder gets a streaming byte window — a DEFLATEd
        // multi-megabyte chart is inflated as it is pulled, never buffered.
        Some(match entry.0 {
            RawEntryLocation::Stored { offset, len } => image::Source::File { path, offset, len },
            RawEntryLocation::Deflated { offset, len } => {
                image::Source::Deflated { path, offset, len }
            }
        })
    }
}

/// The outcome of a [`backfill_image`] attempt — a code so the reader's
/// `status` debug line can report *why* a backfill did nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backfill {
    /// The image's `.fim` now exists (freshly decoded, or already present).
    Ok,
    /// No archive entry's name hashes to this id (past the index cap, or the
    /// pager's id doesn't match the archive — the interesting failure).
    NotIndexed,
    /// The archive couldn't be opened.
    ArchiveError,
    /// The source was found but the decode/write failed.
    DecodeFailed,
}

/// Re-decode one image into the cache from the archive alone — the reader's
/// post-build backfill for an image the fragmented decode *dropped* (#53: the
/// decode runs with the pool warm holding ~76 KB, so a full-page image's
/// buffers can't fit; once the build finishes and the pool frees, the heap
/// recovers and the image decodes fine). Identified only by its content `id`
/// (`name_hash` of the archive entry — from the cached block record), so it
/// opens just the ZIP central directory (not the OPF) and finds the source by
/// id. Returns [`Backfill::Ok`] when the `.fim` now exists (already-present
/// counts). Wholly best-effort: any failure leaves the placeholder, exactly
/// like the decode.
pub fn backfill_image(
    epub_path: &str,
    cache_dir: &str,
    content_width: u32,
    id: ImageId,
    pool: &mut crate::book::inflate::InflatePool,
    storage: &mut dyn Storage,
) -> Backfill {
    let fim = image::fim_path(cache_dir, id);
    if let Some((width, height)) = image::stored_dims(&fim, storage) {
        remember_image(cache_dir, id, width, height, storage);
        return Backfill::Ok; // already decoded (by the build, or a prior backfill)
    }
    let source = {
        let Ok(archive) = crate::book::drive(Archive::open(epub_path, storage)) else {
            return Backfill::ArchiveError;
        };
        match crate::book::drive(archive.raw_entry_by_id(id.source(), storage)) {
            Ok(Some(RawEntry::Stored(w))) => image::Source::File {
                path: w.path,
                offset: w.offset,
                len: w.len,
            },
            Ok(Some(RawEntry::Deflated(w))) => image::Source::Deflated {
                path: w.path,
                offset: w.offset,
                len: w.len,
            },
            _ => return Backfill::NotIndexed, // no entry hashes to this id
        }
    };
    if storage
        .create_dir(&image::bucket_dir(cache_dir, id))
        .is_err()
    {
        return Backfill::DecodeFailed;
    }
    let Ok(mut build) = image::ImageBuild::new(source, storage, content_width, &fim, pool) else {
        return Backfill::DecodeFailed;
    };
    // Drive the whole image to its `.fim` in one call — the heap is recovered
    // now, so this is the fast path, not a trough. Bounded by the one image.
    loop {
        match build.step(storage, pool) {
            Ok(StepState::More) => {}
            Ok(StepState::Done) => break,
            Err(_) => {
                build.reclaim(pool);
                return Backfill::DecodeFailed;
            }
        }
    }
    build.reclaim(pool);
    if let Some((width, height)) = image::stored_dims(&fim, storage) {
        remember_image(cache_dir, id, width, height, storage);
        Backfill::Ok
    } else {
        Backfill::DecodeFailed
    }
}

fn remember_image(
    cache_dir: &str,
    id: ImageId,
    width: u16,
    height: u16,
    storage: &mut dyn Storage,
) {
    let mut manifest = image::Manifest::load(cache_dir, false, storage);
    crate::book::drive(manifest.record(id, width, height, storage));
}

/// A section being decoded to block records, one bounded step per [`pump`].
/// Reads only from storage (never writes), so a caller may write the produced
/// records to the *same* storage between pumps — exactly what the cache builder
/// does.
///
/// [`pump`]: SectionText::pump
pub struct SectionText {
    /// `None` once the section's text is fully pumped: the reader's ~44 KB
    /// inflate window is released *before* the section's image decodes run,
    /// so their windows never stack on top of it.
    reader: Option<EntryReader>,
    emitter: BlockEmitter,
    utf8: Utf8Reassembler,
    /// The section document's directory in the archive — what its image hrefs
    /// resolve against.
    base: String,
    /// A manifest image selected directly for this spine section. It enters
    /// the ordinary image pipeline as one synthetic block-level figure.
    image: Option<String>,
    /// The entry's compressed bytes are fully pumped; only the emitter's
    /// (re-entrant) final flush remains — it can stop at `data:` image drain
    /// points, so the section may take several more pumps to finish.
    text_drained: bool,
    finished: bool,
}

impl SectionText {
    /// The directory image hrefs from this section resolve against.
    #[must_use]
    pub fn base(&self) -> &str {
        &self.base
    }

    /// Drain the images the emitter has seen since the last call (offsets into
    /// the same `out` buffer the pumps have been filling).
    pub fn take_images(&mut self) -> alloc::vec::Vec<PendingImage> {
        self.emitter.take_images()
    }

    /// Swap pending images into the builder's reusable batch.
    pub fn swap_images(&mut self, batch: &mut alloc::vec::Vec<PendingImage>) {
        self.emitter.swap_images(batch);
    }

    fn anchor_record(&self, hash: u32) -> Option<u32> {
        self.emitter.anchor_record(hash)
    }

    /// Decoded `data:` image payload bytes awaiting the cache builder's spill
    /// (see [`BlockEmitter::data_bytes`]).
    #[must_use]
    pub fn data_bytes(&self) -> &[u8] {
        self.emitter.data_bytes()
    }

    /// The builder consumed [`data_bytes`](Self::data_bytes).
    pub fn clear_data(&mut self) {
        self.emitter.clear_data()
    }

    /// Whether an in-flight `data:` image was dropped after handing bytes
    /// over — the builder discards its spill (cleared by the call).
    pub fn take_data_abandoned(&mut self) -> bool {
        self.emitter.take_data_abandoned()
    }

    /// The `(id, decoded length)` of a `data:` image that completed at this
    /// drain stop (see [`BlockEmitter::take_data_completed`]).
    pub fn take_data_completed(&mut self) -> Option<(u32, u64)> {
        self.emitter.take_data_completed()
    }

    /// Retire the section, returning its inflate window (still held when the
    /// text never finished — an interrupted build) to the pool.
    pub fn reclaim(self, pool: &mut crate::book::inflate::InflatePool) {
        if let Some(reader) = self.reader {
            reader.reclaim(pool);
        }
    }

    /// Decode one step, appending completed block records to `out`.
    pub async fn pump(
        &mut self,
        storage: &mut (impl AsyncStorage + ?Sized),
        pool: &mut crate::book::inflate::InflatePool,
        out: &mut Vec<u8>,
    ) -> Result<StepState, EpubError> {
        if self.finished {
            return Ok(StepState::Done);
        }
        if let Some(href) = self.image.take() {
            self.emitter.push_figure(href, out);
            self.text_drained = true;
            return Ok(StepState::More);
        }
        // A previous pump stopped at the emitter's per-push image cap (or a
        // `data:` image drain point): consume the parked markup instead of
        // pulling new input (which would overflow the carry) — one bounded
        // resume per pump, mirroring an inflate step. This runs in the final
        // flush phase too: a drain point must reach the caller between any
        // two data-image completions, or their payloads would concatenate.
        if self.emitter.has_parked() {
            self.emitter.resume(out);
            if self.emitter.out_of_memory() {
                return Err(EpubError::OutOfMemory);
            }
            return Ok(StepState::More);
        }
        if !self.text_drained {
            // Split the borrow so the sink can touch the other fields while
            // `reader` is borrowed by `pump`.
            let Self {
                reader,
                emitter,
                utf8,
                ..
            } = self;
            let Some(entry_reader) = reader.as_mut() else {
                self.finished = true;
                return Ok(StepState::Done);
            };
            let mut feed_oom = false;
            let more = entry_reader
                .pump_partial(storage, &mut |bytes| {
                    let Some(consumed) =
                        utf8.feed_partial(bytes, &mut |text| emitter.push_borrowed(text, out))
                    else {
                        feed_oom = true;
                        return 0;
                    };
                    if emitter.out_of_memory() {
                        feed_oom = true;
                    }
                    consumed
                })
                .await?;
            if feed_oom || self.emitter.out_of_memory() {
                return Err(EpubError::OutOfMemory);
            }
            if more {
                return Ok(StepState::More);
            }
            self.utf8.finish();
            self.text_drained = true;
            // The last chunk may have ended at a `data:` drain point (an
            // image completing right at the entry's end): hand it to the
            // caller before the final flush consumes any further markup. An
            // ordinary image-cap backlog stays: the final flush below
            // consumes it in one go, exactly as before #55.
            if self.emitter.data_backlog() {
                return Ok(StepState::More);
            }
        }
        // End of the entry's bytes: the emitter's final flush. Re-entrant — it
        // stops at `data:` image drain points, so the section may take several
        // more pumps (the builder drains the payload bytes between them).
        let done = self.emitter.finish(out);
        if self.emitter.out_of_memory() {
            return Err(EpubError::OutOfMemory);
        }
        if !done {
            return Ok(StepState::More);
        }
        self.finished = true;
        // Return the ~44 KB inflate window to the pool before the image
        // decodes start — they borrow from the same pool.
        if let Some(reader) = self.reader.take() {
            reader.reclaim(pool);
        }
        Ok(StepState::Done)
    }

    /// The section's decode progress as `(consumed, total)` compressed bytes,
    /// while its entry is still streaming — `None` once the reader retired
    /// (text done). Drives the reader's "Restoring your place" percentage,
    /// which is otherwise stuck at 0 for the whole single-section wait.
    pub fn progress(&self) -> Option<(u64, u64)> {
        self.reader.as_ref().map(EntryReader::progress)
    }
}

/// Parse only the book metadata (title/author) from the EPUB at `path`: the
/// container plus the OPF's `<metadata>` block, skipping spine resolution and
/// stylesheet reads. Used to backfill the metadata sidecar of a cache built by
/// firmware that predates it — without re-decoding the book.
pub(crate) fn read_meta(path: &str, storage: &mut dyn Storage) -> Result<BookMeta, EpubError> {
    // A transient sidecar-backfill read at open time: a throwaway pool is fine.
    let mut pool = crate::book::inflate::InflatePool::new();
    let archive = crate::book::drive(Archive::open(path, storage))?;
    crate::book::drive(validate_mimetype(&archive, storage, &mut pool))?;
    let container =
        crate::book::drive(archive.read_small(CONTAINER, SMALL_CAP, storage, &mut pool))?;
    let opf_path = find_opf(&container).ok_or(EpubError::Malformed)?;
    if !archive.has(opf_path) {
        return Err(EpubError::Malformed);
    }
    let mut parser = OpfParser::new();
    let mut utf8 = Utf8Reassembler::new();
    crate::book::drive(archive.stream(opf_path, storage, &mut pool, &mut |bytes| {
        if !utf8.feed(bytes, &mut |text| parser.push(text)) {
            parser.out_of_memory = true;
            return false;
        }
        // The dc block sits at the top of the OPF; once it closes there is
        // nothing left to find, so skip the (possibly huge) manifest.
        !parser.meta_done
    }))?;
    utf8.finish();
    if parser.out_of_memory {
        return Err(EpubError::OutOfMemory);
    }
    parser
        .finish()
        .map(|doc| doc.meta)
        .ok_or(EpubError::OutOfMemory)
}

/// Read the EPUB 3 navigation document (or EPUB 2 NCX fallback) on demand.
/// A still-running normal decode is paused first so this can reuse its pooled
/// buffers; keeping the read behind Contents leaves book-open TTFR unchanged.
pub(crate) fn read_toc(
    path: &str,
    storage: &mut dyn Storage,
    pool: &mut crate::book::inflate::InflatePool,
) -> Result<Toc, EpubError> {
    use self::navigation::{Kind, Parser};

    let mut archive = crate::book::drive(Archive::open_unindexed(path, storage))?;
    crate::book::drive(validate_mimetype(&archive, storage, pool))?;
    let container = crate::book::drive(archive.read_small(CONTAINER, SMALL_CAP, storage, pool))?;
    let opf_path = find_opf(&container).ok_or(EpubError::Malformed)?;
    if !archive.has(opf_path) {
        return Err(EpubError::Malformed);
    }

    let mut opf = OpfParser::new();
    let mut utf8 = Utf8Reassembler::new();
    crate::book::drive(archive.stream(opf_path, storage, pool, &mut |bytes| {
        if !utf8.feed(bytes, &mut |text| opf.push(text)) {
            opf.out_of_memory = true;
            return false;
        }
        true
    }))?;
    utf8.finish();
    let OpfDoc {
        mut items,
        idrefs,
        nav_href,
        ncx_href,
        ..
    } = opf.finish().ok_or(EpubError::OutOfMemory)?;
    crate::book::drive(collect_fallback_targets(
        &archive, opf_path, &mut items, storage, pool,
    ))?;
    let base = parent_dir(opf_path);
    let (spine, spine_images) =
        crate::book::drive(resolve_spine(&mut archive, base, &items, &idrefs, storage))?;
    drop((items, idrefs));
    let (href, kind) = if let Some(href) = nav_href {
        (href, Kind::Epub3)
    } else if let Some(href) = ncx_href {
        (href, Kind::Ncx)
    } else {
        return Ok(Toc::default());
    };
    let nav_path = resolve(base, &href).ok_or(EpubError::OutOfMemory)?;
    if !archive.has(&nav_path) {
        return Ok(Toc::default());
    }

    let nav_base = parent_dir(&nav_path);
    let mut toc = Toc::default();
    let mut parser = Parser::new(kind);
    let mut nav_utf8 = Utf8Reassembler::new();
    let mut nav_oom = false;
    crate::book::drive(archive.stream(&nav_path, storage, pool, &mut |bytes| {
        if !nav_utf8.feed(bytes, &mut |text| {
            parser.push(text, &mut |link| {
                let Some(name) = resolve(nav_base, &link.href) else {
                    nav_oom = true;
                    return;
                };
                let Some(section) = spine
                    .iter()
                    .position(|candidate| candidate.matches(&archive, &spine_images, &name))
                else {
                    return;
                };
                let anchor_hash = fragment_hash(&link.href);
                if !navigation::push_entry(&mut toc, link, section, anchor_hash) {
                    nav_oom = true;
                }
            });
        }) {
            parser.out_of_memory = true;
            return false;
        }
        !parser.out_of_memory && !nav_oom
    }))?;
    nav_utf8.finish();
    if parser.out_of_memory || nav_oom {
        return Err(EpubError::OutOfMemory);
    }
    resolve_toc_anchors(&archive, &spine, &mut toc, storage, pool);
    Ok(toc)
}

/// Hash a percent-decoded URL fragment without allocating its decoded copy.
fn fragment_hash(href: &str) -> Option<u32> {
    let fragment = href.split_once('#')?.1;
    if fragment.is_empty() {
        return None;
    }
    let mut hash = 0x811c_9dc5_u32;
    let bytes = fragment.as_bytes();
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let (byte, consumed) = if byte == b'%' {
            match (
                bytes.get(at + 1).and_then(|&byte| hex(byte)),
                bytes.get(at + 2).and_then(|&byte| hex(byte)),
            ) {
                (Some(hi), Some(lo)) => (hi << 4 | lo, 3),
                _ => (byte, 1),
            }
        } else {
            (byte, 1)
        };
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
        at += consumed;
    }
    Some(hash)
}

/// Resolve fragments only for sections that contain more than one TOC target.
/// A one-entry section already lands at its document start; reparsing every
/// chapter in a 100-section textbook would make opening Contents needlessly
/// slow. Shared-document outlines are the case where discarding fragments
/// makes distinct entries incorrect, so those sections get one bounded pass
/// through the real XHTML emitter.
fn resolve_toc_anchors(
    archive: &Archive,
    spine: &[SpineItem],
    toc: &mut Toc,
    storage: &mut dyn Storage,
    pool: &mut crate::book::inflate::InflatePool,
) {
    let Some(mut records) = pool.take_records(super::RECORD_CAPACITY) else {
        return;
    };
    for index in 0..toc.entries().len() {
        let Some(section) = toc.entries().get(index).map(|entry| entry.section()) else {
            continue;
        };
        if toc
            .entries()
            .get(..index)
            .unwrap_or(&[])
            .iter()
            .any(|entry| entry.section() == section)
            || toc.anchor_hashes(section).take(2).count() < 2
        {
            continue;
        }
        let Some(SpineItem::Xhtml(entry_index)) = spine.get(section) else {
            continue;
        };
        let Ok(reader) =
            crate::book::drive(archive.open_entry_at(usize::from(*entry_index), storage, pool))
        else {
            continue;
        };
        let mut text = SectionText {
            reader: Some(reader),
            emitter: BlockEmitter::with_anchor_hashes(None, toc.anchor_hashes(section)),
            utf8: Utf8Reassembler::new(),
            base: String::new(),
            image: None,
            text_drained: false,
            finished: false,
        };
        loop {
            let more = crate::book::drive(text.pump(storage, pool, &mut records));
            drop(text.take_images());
            text.clear_data();
            let _ = text.take_data_abandoned();
            let _ = text.take_data_completed();
            records.clear();
            let all_found = toc
                .anchor_hashes(section)
                .all(|hash| text.anchor_record(hash).is_some());
            if all_found || !matches!(more, Ok(StepState::More)) {
                break;
            }
        }
        toc.set_anchor_records(section, |hash| text.anchor_record(hash));
        text.reclaim(pool);
    }
    pool.give_records(records);
}

/// Fixed path of the EPUB container manifest.
const CONTAINER: &str = "META-INF/container.xml";
const MIMETYPE: &str = "mimetype";
const EPUB_MIMETYPE: &[u8] = b"application/epub+zip";
/// Cap for whole-in-memory manifest reads (container/OPF header). The OPF is
/// *streamed*, not read through this, so a huge manifest can't blow it.
const SMALL_CAP: usize = 64 * 1024;

/// Validate a present EPUB media-type marker in one fixed-size streaming
/// buffer. Old but otherwise readable books that omit the marker remain
/// accepted; a present value must be exact per OCF (no BOM or whitespace).
async fn validate_mimetype(
    archive: &Archive,
    storage: &mut (impl AsyncStorage + ?Sized),
    pool: &mut crate::book::inflate::InflatePool,
) -> Result<(), EpubError> {
    if !archive.has(MIMETYPE) {
        return Ok(());
    }
    if let Some(valid) = archive.stored_mimetype_is_valid(storage).await? {
        return valid.then_some(()).ok_or(EpubError::InvalidMimetype);
    }
    let mut value = [0; EPUB_MIMETYPE.len()];
    let mut len: usize = 0;
    let mut valid = true;
    archive
        .stream(MIMETYPE, storage, pool, &mut |bytes| {
            let Some(end) = len.checked_add(bytes.len()) else {
                valid = false;
                return false;
            };
            let Some(out) = value.get_mut(len..end) else {
                valid = false;
                return false;
            };
            out.copy_from_slice(bytes);
            len = end;
            true
        })
        .await?;
    if valid && len == value.len() && value == EPUB_MIMETYPE {
        Ok(())
    } else {
        Err(EpubError::InvalidMimetype)
    }
}

/// Reassembles UTF-8 across arbitrary byte-chunk boundaries: an inflate block
/// can split a multi-byte character, and the downstream text parsers want
/// `&str`. Carries at most the 1–3 trailing bytes of a split character
/// between feeds — the chunk itself is validated and emitted **borrowed**,
/// never copied. (An earlier version buffered every whole chunk through the
/// carry, and its per-section 8 KB reserve was the decode's deterministic
/// out-of-memory at the heap trough: `fail_site=34:8192`.)
struct Utf8Reassembler {
    /// The split character's prefix: length < 4 always, so [`feed`] never
    /// allocates more than a few bytes.
    ///
    /// [`feed`]: Self::feed
    carry: Vec<u8>,
}

impl Utf8Reassembler {
    fn new() -> Self {
        Self { carry: Vec::new() }
    }

    /// Hand every complete `&str` run of `bytes` to `emit` (borrowed from the
    /// chunk where possible), keeping a trailing incomplete character for next
    /// time and skipping invalid sequences. `false` = the (tiny) carry could
    /// not allocate — callers surface their own out-of-memory error.
    #[must_use]
    fn feed(&mut self, bytes: &[u8], emit: &mut dyn FnMut(&str)) -> bool {
        self.feed_partial(bytes, &mut |text| {
            emit(text);
            text.len()
        })
        .is_some_and(|consumed| consumed == bytes.len())
    }

    /// The borrowed-input variant: `emit` returns the accepted byte prefix and
    /// this returns the corresponding prefix of `bytes`. A rejected suffix
    /// stays in the inflater's output buffer for the next bounded slice.
    fn feed_partial(&mut self, bytes: &[u8], emit: &mut dyn FnMut(&str) -> usize) -> Option<usize> {
        fn accepted(text: &str, requested: usize) -> usize {
            let mut used = requested.min(text.len());
            while !text.is_char_boundary(used) {
                used -= 1;
            }
            used
        }

        let mut consumed = 0;
        // A complete carried character may be waiting because the downstream
        // paused just as it was assembled. Retry it before consuming new input.
        if let Ok(text) = core::str::from_utf8(&self.carry) {
            if !text.is_empty() {
                if accepted(text, emit(text)) < text.len() {
                    return Some(0);
                }
                self.carry.clear();
            }
        }
        // First finish the character split at the previous chunk boundary:
        // move bytes over one at a time until the carry parses, is provably
        // junk (a UTF-8 char is at most 4 bytes), or the input runs out.
        while !self.carry.is_empty() {
            let Some(&byte) = bytes.get(consumed) else {
                return Some(consumed);
            };
            if self.carry.try_reserve(1).is_err() {
                crate::book::inflate::mark_sized(34, 1);
                return None;
            }
            self.carry.push(byte);
            consumed += 1;
            match core::str::from_utf8(&self.carry) {
                Ok(text) => {
                    if accepted(text, emit(text)) < text.len() {
                        return Some(consumed);
                    }
                    self.carry.clear();
                }
                // Still a valid prefix of a longer character: keep collecting.
                Err(e) if e.error_len().is_none() && self.carry.len() < 4 => {}
                // Provably invalid: drop it (junk input loses junk bytes).
                Err(_) => self.carry.clear(),
            }
        }
        // Then walk the chunk itself, emitting each valid run in place and
        // skipping invalid sequences, until only a trailing incomplete
        // character (if any) remains for the carry.
        loop {
            let rest = bytes.get(consumed..).unwrap_or(&[]);
            match core::str::from_utf8(rest) {
                Ok(text) => {
                    return Some(consumed + accepted(text, emit(text)));
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    if let Ok(text) = core::str::from_utf8(rest.get(..valid).unwrap_or(&[])) {
                        let used = accepted(text, emit(text));
                        if used < text.len() {
                            return Some(consumed + used);
                        }
                    }
                    consumed += valid;
                    let after = rest.get(valid..).unwrap_or(&[]);
                    match e.error_len() {
                        // An invalid sequence mid-chunk: skip it, keep going.
                        Some(skip) => consumed += skip.min(after.len()),
                        // An incomplete character at the chunk's end: carry it
                        // (at most 3 bytes).
                        None => {
                            if self.carry.try_reserve(after.len()).is_err() {
                                crate::book::inflate::mark_sized(34, after.len());
                                return None;
                            }
                            self.carry.extend_from_slice(after);
                            return Some(consumed + after.len());
                        }
                    }
                }
            }
        }
    }

    /// End of stream: an incomplete carried character is abandoned (the carry
    /// can never hold complete text — [`feed`](Self::feed) emits that
    /// immediately).
    fn finish(&mut self) {
        self.carry.clear();
    }
}

#[cfg(feature = "fuzzing")]
pub(super) fn fuzz_utf8_feed(input: &[u8], mut seed: u64, out: &mut Vec<u8>) -> bool {
    let mut utf8 = Utf8Reassembler::new();
    let mut at = 0;
    while at < input.len() {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let width = 1 + (seed as usize % 257);
        let end = at.saturating_add(width).min(input.len());
        let Some(chunk) = input.get(at..end) else {
            return false;
        };
        let mut consumed = 0;
        while consumed < chunk.len() {
            let Some(used) = utf8.feed_partial(chunk.get(consumed..).unwrap_or(&[]), &mut |text| {
                out.extend_from_slice(text.as_bytes());
                text.len()
            }) else {
                return false;
            };
            if used == 0 {
                return false;
            }
            consumed += used;
        }
        at = end;
    }
    utf8.finish();
    true
}

#[cfg(feature = "fuzzing")]
pub(super) fn fuzz_css_parse(css: &mut [u8]) -> bool {
    let valid_before = core::str::from_utf8(css).is_ok();
    let mut emphasis = Emphasis::default();
    emphasis.parse_into_bytes(css);
    !valid_before || core::str::from_utf8(css).is_ok()
}

/// The OPF path named in `container.xml`'s `<rootfile full-path="…"/>`.
fn find_opf(container: &[u8]) -> Option<&str> {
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
    value.get(..end)
}

/// Copy a borrowed parser field into one exactly-sized, fallibly allocated
/// buffer. Callers prepare these before mutating their destination collection.
fn try_string(value: &str) -> Option<String> {
    let mut owned = String::new();
    owned.try_reserve_exact(value.len()).ok()?;
    owned.push_str(value);
    Some(owned)
}

/// The directory portion of an entry path (`"OPS/content.opf"` → `"OPS"`,
/// `"content.opf"` → `""`). Spine hrefs resolve relative to it.
fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("")
}

#[derive(Clone, Copy)]
enum SpineItem {
    Xhtml(u16),
    Image(u16),
}

impl SpineItem {
    fn matches(&self, archive: &Archive, images: &[String], name: &str) -> bool {
        match self {
            Self::Xhtml(index) => archive.entry_name(usize::from(*index)) == Some(name),
            Self::Image(index) => images
                .get(usize::from(*index))
                .is_some_and(|path| path == name),
        }
    }
}

struct ResourceFallback {
    from: String,
    to: String,
}

async fn resolve_spine(
    archive: &mut Archive,
    base: &str,
    items: &[Item],
    idrefs: &[String],
    storage: &mut (impl AsyncStorage + ?Sized),
) -> Result<(Vec<SpineItem>, Vec<String>), EpubError> {
    let mut spine = Vec::new();
    let mut images = Vec::new();
    for idref in idrefs {
        let Some(item) = supported_fallback(items, idref, |href| {
            is_content_href(href) || is_supported_image_href(href)
        }) else {
            continue;
        };
        let name = resolve(base, &item.href).ok_or(EpubError::OutOfMemory)?;
        let selected = if is_content_href(&item.href) {
            archive
                .entry_index(&name)
                .and_then(|index| u16::try_from(index).ok())
                .map(SpineItem::Xhtml)
        } else if archive.raw_entry_location(&name, storage).await.is_ok() {
            let index = u16::try_from(images.len()).ok();
            if index.is_some() {
                images.try_reserve(1).map_err(|_| EpubError::OutOfMemory)?;
                images.push(name);
            }
            index.map(SpineItem::Image)
        } else {
            None
        };
        if let Some(selected) = selected {
            spine.try_reserve(1).map_err(|_| {
                crate::book::inflate::mark(21);
                EpubError::OutOfMemory
            })?;
            spine.push(selected);
        }
    }
    Ok((spine, images))
}

fn resolve_image_fallbacks(base: &str, items: &[Item]) -> Result<Vec<ResourceFallback>, EpubError> {
    let mut fallbacks = Vec::new();
    for item in items
        .iter()
        .filter(|item| item.fallback.is_some() && !is_supported_image_href(&item.href))
    {
        let Some(target) = item
            .fallback
            .as_deref()
            .and_then(|id| supported_fallback(items, id, is_supported_image_href))
        else {
            continue;
        };
        let from = resolve(base, &item.href).ok_or(EpubError::OutOfMemory)?;
        let to = resolve(base, &target.href).ok_or(EpubError::OutOfMemory)?;
        fallbacks
            .try_reserve(1)
            .map_err(|_| EpubError::OutOfMemory)?;
        fallbacks.push(ResourceFallback { from, to });
    }
    Ok(fallbacks)
}

/// Follow one manifest chain with an item-count bound: missing ids and cycles
/// simply select nothing.
fn supported_fallback<'a>(
    items: &'a [Item],
    start: &str,
    supported: impl Fn(&str) -> bool,
) -> Option<&'a Item> {
    let mut id = start;
    for _ in 0..=items.len() {
        let item = items.iter().find(|item| item.id == id)?;
        if supported(&item.href) {
            return Some(item);
        }
        id = item.fallback.as_deref()?;
    }
    None
}

/// Resolve a manifest `href` (relative to the OPF directory `base`) to a ZIP
/// entry name: percent-decoded, fragment-stripped, and path-normalised. The
/// one fallible allocation becomes the returned `String`; decoding and
/// normalisation use that buffer in place.
fn resolve(base: &str, href: &str) -> Option<String> {
    let href = href.split('#').next().unwrap_or(href);
    let capacity = base
        .len()
        .checked_add(usize::from(!base.is_empty()))?
        .checked_add(href.len())?;
    let mut path = Vec::new();
    path.try_reserve_exact(capacity).ok()?;
    append_base(&mut path, base);
    append_percent_decoded(&mut path, href);
    // Preserve the old all-or-nothing decode behaviour: one invalid escape
    // leaves the complete href encoded, using the same buffer.
    if core::str::from_utf8(&path).is_err() {
        path.clear();
        append_base(&mut path, base);
        path.extend_from_slice(href.as_bytes());
    }
    normalize(&mut path);
    String::from_utf8(path).ok()
}

/// Append the section directory and its separator to the reserved result.
fn append_base(path: &mut Vec<u8>, base: &str) {
    if !base.is_empty() {
        path.extend_from_slice(base.as_bytes());
        path.push(b'/');
    }
}

/// Percent-decode straight into the reserved result.
fn append_percent_decoded(path: &mut Vec<u8>, href: &str) {
    let bytes = href.as_bytes();
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        if byte == b'%' {
            let hi = bytes.get(at + 1).and_then(|&byte| hex(byte));
            let lo = bytes.get(at + 2).and_then(|&byte| hex(byte));
            if let (Some(hi), Some(lo)) = (hi, lo) {
                path.push(hi << 4 | lo);
                at += 3;
                continue;
            }
        }
        path.push(byte);
        at += 1;
    }
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Collapse `.`/`..` segments in place. `read` never trails `write`, so bytes
/// can safely move toward the front of the same buffer.
fn normalize(path: &mut Vec<u8>) {
    let mut read = 0;
    let mut write = 0;
    while read < path.len() {
        while path.get(read) == Some(&b'/') {
            read += 1;
        }
        let start = read;
        while path.get(read).is_some_and(|&byte| byte != b'/') {
            read += 1;
        }
        match path.get(start..read) {
            Some(b"") | Some(b".") => {}
            Some(b"..") => {
                while write > 0 {
                    write -= 1;
                    if path.get(write) == Some(&b'/') {
                        break;
                    }
                }
            }
            Some(_) => {
                if write > 0 {
                    if let Some(slot) = path.get_mut(write) {
                        *slot = b'/';
                    }
                    write += 1;
                }
                for source in start..read {
                    let Some(byte) = path.get(source).copied() else {
                        break;
                    };
                    if let Some(slot) = path.get_mut(write) {
                        *slot = byte;
                    }
                    write += 1;
                }
            }
            None => break,
        }
    }
    path.truncate(write);
}

/// A manifest `<item>` needed by the spine or a fallback chain.
struct Item {
    id: String,
    href: String,
    fallback: Option<String>,
}

/// Which OPF metadata element's text a capture collects.
#[derive(Clone, Copy)]
enum MetaField {
    Title,
    Author,
}

/// An in-progress metadata text capture: everything between a `<dc:title>` /
/// `<dc:creator>` open tag and the next tag.
struct Capture {
    field: MetaField,
    text: String,
}

/// Everything [`OpfParser`] extracts from the package file.
struct OpfDoc {
    items: Vec<Item>,
    idrefs: Vec<String>,
    css_hrefs: Vec<String>,
    nav_href: Option<String>,
    ncx_href: Option<String>,
    meta: BookMeta,
}

/// Streaming OPF reader: collects content-document manifest items, the
/// ordered spine `idref`s and the dc metadata while never holding the whole
/// OPF. Carries an incomplete `<…>` tag across chunk boundaries.
struct OpfParser {
    items: Vec<Item>,
    idrefs: Vec<String>,
    /// A second streaming pass keeps only image endpoints named by fallback
    /// chains. `None` is the ordinary package parse.
    target_ids: Option<Vec<String>>,
    /// Hrefs of stylesheet manifest items, parsed for class/element emphasis.
    css_hrefs: Vec<String>,
    nav_href: Option<String>,
    ncx_href: Option<String>,
    meta: BookMeta,
    /// The dc element text being collected, while one is open.
    capture: Option<Capture>,
    /// Set once `</metadata>` is seen — a metadata-only parse ([`read_meta`])
    /// stops streaming there instead of walking the whole manifest.
    meta_done: bool,
    carry: String,
    /// Set if any growth allocation failed; the caller turns it into a notice.
    out_of_memory: bool,
}

impl OpfParser {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            idrefs: Vec::new(),
            target_ids: None,
            css_hrefs: Vec::new(),
            nav_href: None,
            ncx_href: None,
            meta: BookMeta::default(),
            capture: None,
            meta_done: false,
            carry: String::new(),
            out_of_memory: false,
        }
    }

    fn for_targets(target_ids: Vec<String>) -> Self {
        Self {
            target_ids: Some(target_ids),
            ..Self::new()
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
        let mut buf = core::mem::take(&mut self.carry);
        let mut rest = buf.as_str();
        loop {
            let Some(lt) = rest.find('<') else {
                self.capture_text(rest);
                rest = "";
                break;
            };
            // All offsets here are `find` indices over ASCII `<`/`>` — char
            // boundaries — so the `.get`s are total.
            self.capture_text(rest.get(..lt).unwrap_or(""));
            let tag_start = rest.get(lt..).unwrap_or("");
            let Some(gt) = tag_start.find('>') else {
                // Tag continues past this chunk; carry from '<' onward.
                rest = tag_start;
                break;
            };
            self.tag(tag_start.get(1..gt).unwrap_or(""));
            rest = tag_start.get(gt + 1..).unwrap_or("");
        }
        let keep_from = buf.len().saturating_sub(rest.len());
        buf.drain(..keep_from);
        self.carry = buf;
        // A never-closing '<' must not grow the carry unbounded.
        if self.carry.len() > MAX_TAG {
            self.carry.clear();
        }
    }

    /// Handle one tag body (between `<` and `>`).
    fn tag(&mut self, body: &str) {
        // Any tag — normally the matching `</dc:…>` — ends a metadata text
        // capture: Dublin Core elements hold plain text, never nested markup.
        if let Some(capture) = self.capture.take() {
            if !self.meta.store(capture.field, &capture.text) {
                self.out_of_memory = true;
                return;
            }
        }
        if let Some(closing) = body.strip_prefix('/') {
            if local_name(closing.trim_end()).eq_ignore_ascii_case("metadata") {
                self.meta_done = true;
            }
            return;
        }
        let name_end = body
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(body.len());
        let name = body.get(..name_end).unwrap_or("");
        if self.target_ids.is_some() {
            if name == "item" {
                self.target_item(body);
            }
            return;
        }
        match name {
            "item" => {
                if let Some(href) = attr(body, "href") {
                    if self.nav_href.is_none()
                        && attr(body, "properties").is_some_and(|v| {
                            v.split_ascii_whitespace()
                                .any(|token| token.eq_ignore_ascii_case("nav"))
                        })
                    {
                        self.nav_href = try_string(href);
                        if self.nav_href.is_none() {
                            self.out_of_memory = true;
                            return;
                        }
                    }
                    if self.ncx_href.is_none()
                        && attr(body, "media-type")
                            .is_some_and(|v| v.eq_ignore_ascii_case("application/x-dtbncx+xml"))
                    {
                        self.ncx_href = try_string(href);
                        if self.ncx_href.is_none() {
                            self.out_of_memory = true;
                            return;
                        }
                    }
                    let fallback = attr(body, "fallback");
                    if is_content_href(href) || fallback.is_some() {
                        if let Some(id) = attr(body, "id") {
                            self.store_item(id, href, fallback);
                        }
                    }
                    if is_css_href(href) {
                        let Some(href) = try_string(href) else {
                            self.out_of_memory = true;
                            return;
                        };
                        if self.css_hrefs.try_reserve(1).is_err() {
                            self.out_of_memory = true;
                            return;
                        }
                        self.css_hrefs.push(href);
                    }
                }
            }
            "itemref" => {
                if attr(body, "linear").is_some_and(|v| v.eq_ignore_ascii_case("no")) {
                    return;
                }
                if let Some(idref) = attr(body, "idref") {
                    let Some(idref) = try_string(idref) else {
                        self.out_of_memory = true;
                        return;
                    };
                    if self.idrefs.try_reserve(1).is_err() {
                        self.out_of_memory = true;
                        return;
                    }
                    self.idrefs.push(idref);
                }
            }
            name => {
                // Dublin Core metadata carries a namespace prefix (`dc:title`,
                // rarely `opf:` or none), so match on the local name.
                let field = match local_name(name) {
                    n if n.eq_ignore_ascii_case("title") => MetaField::Title,
                    n if n.eq_ignore_ascii_case("creator") => MetaField::Author,
                    _ => return,
                };
                self.begin_capture(field, body);
            }
        }
    }

    fn target_item(&mut self, body: &str) {
        let (Some(id), Some(href)) = (attr(body, "id"), attr(body, "href")) else {
            return;
        };
        if is_supported_image_href(href)
            && self
                .target_ids
                .as_ref()
                .is_some_and(|targets| targets.iter().any(|target| target == id))
        {
            self.store_item(id, href, None);
        }
    }

    fn store_item(&mut self, id: &str, href: &str, fallback: Option<&str>) {
        let Some(id) = try_string(id) else {
            self.out_of_memory = true;
            return;
        };
        let Some(href) = try_string(href) else {
            self.out_of_memory = true;
            return;
        };
        let fallback = match fallback {
            Some(value) => match try_string(value) {
                Some(value) => Some(value),
                None => {
                    self.out_of_memory = true;
                    return;
                }
            },
            None => None,
        };
        if self.items.try_reserve(1).is_err() {
            self.out_of_memory = true;
            return;
        }
        self.items.push(Item { id, href, fallback });
    }

    /// Start collecting text for `field` — unless it already holds a value
    /// (the first declaration wins) or the element self-closes (no text
    /// follows).
    fn begin_capture(&mut self, field: MetaField, body: &str) {
        let filled = match field {
            MetaField::Title => self.meta.title.is_some(),
            MetaField::Author => self.meta.author.is_some(),
        };
        if filled || body.trim_end().ends_with('/') {
            return;
        }
        let mut text = String::new();
        if text.try_reserve(MAX_META_TEXT).is_err() {
            self.out_of_memory = true;
            return;
        }
        self.capture = Some(Capture { field, text });
    }

    /// Append element text to the open capture, bounded to [`MAX_META_TEXT`]
    /// bytes (a title is a line, not a chapter) — excess is silently dropped.
    fn capture_text(&mut self, text: &str) {
        let Some(capture) = &mut self.capture else {
            return;
        };
        for c in text.chars() {
            if capture.text.len() + c.len_utf8() > MAX_META_TEXT {
                return;
            }
            // Never reallocates: MAX_META_TEXT was reserved at capture start.
            capture.text.push(c);
        }
    }

    fn finish(mut self) -> Option<OpfDoc> {
        if self.out_of_memory {
            return None;
        }
        // A capture the document never closed (truncated OPF) still counts.
        if let Some(capture) = self.capture.take() {
            if !self.meta.store(capture.field, &capture.text) {
                return None;
            }
        }
        Some(OpfDoc {
            items: self.items,
            idrefs: self.idrefs,
            css_hrefs: self.css_hrefs,
            nav_href: self.nav_href,
            ncx_href: self.ncx_href,
            meta: self.meta,
        })
    }
}

/// Resolve backward manifest references without retaining every image entry:
/// most packages finish in one pass; books with image fallbacks stream the OPF
/// once more and keep only the named endpoints.
async fn collect_fallback_targets(
    archive: &Archive,
    opf_path: &str,
    items: &mut Vec<Item>,
    storage: &mut (impl AsyncStorage + ?Sized),
    pool: &mut crate::book::inflate::InflatePool,
) -> Result<(), EpubError> {
    let mut targets = Vec::new();
    for fallback in items.iter().filter_map(|item| item.fallback.as_deref()) {
        if items.iter().any(|item| item.id == fallback)
            || targets.iter().any(|target: &String| target == fallback)
        {
            continue;
        }
        targets.try_reserve(1).map_err(|_| EpubError::OutOfMemory)?;
        targets.push(try_string(fallback).ok_or(EpubError::OutOfMemory)?);
    }
    if targets.is_empty() {
        return Ok(());
    }

    let mut parser = OpfParser::for_targets(targets);
    let mut utf8 = Utf8Reassembler::new();
    archive
        .stream(opf_path, storage, pool, &mut |bytes| {
            if !utf8.feed(bytes, &mut |text| parser.push(text)) {
                parser.out_of_memory = true;
                return false;
            }
            true
        })
        .await?;
    utf8.finish();
    let extra = parser.finish().ok_or(EpubError::OutOfMemory)?.items;
    items
        .try_reserve(extra.len())
        .map_err(|_| EpubError::OutOfMemory)?;
    items.extend(extra);
    Ok(())
}

/// Byte bound for one captured metadata text ([`OpfParser::capture_text`]).
const MAX_META_TEXT: usize = 256;

/// The tag name without its namespace prefix (`dc:title` → `title`).
fn local_name(name: &str) -> &str {
    name.rsplit_once(':').map_or(name, |(_, local)| local)
}

/// Decode a captured metadata text for display: character entities resolved
/// (`&amp;` → `&`), whitespace runs collapsed to single spaces, and the ends
/// trimmed — OPF pretty-printing wraps long titles across indented lines.
fn decode_meta_text(raw: &str) -> Option<String> {
    let mut out = String::new();
    out.try_reserve_exact(raw.len()).ok()?;
    let mut whitespace = false;
    let mut rest = raw;
    while let Some(c) = rest.chars().next() {
        if c == '&' {
            // `is_final: true` (the capture is complete), so the span is
            // always resolved — never deferred for more input.
            if let Some((consumed, resolved)) = entity_span(rest, true) {
                match resolved {
                    Some(ch) => push_meta_char(&mut out, ch, &mut whitespace),
                    // Unknown entity: keep it literally, like the prose pass.
                    None => {
                        for ch in rest.get(..consumed).unwrap_or("").chars() {
                            push_meta_char(&mut out, ch, &mut whitespace);
                        }
                    }
                }
                rest = rest.get(consumed..).unwrap_or("");
                continue;
            }
        }
        push_meta_char(&mut out, c, &mut whitespace);
        rest = rest.get(c.len_utf8()..).unwrap_or("");
    }
    Some(out)
}

/// Append one decoded metadata character while collapsing whitespace in place.
fn push_meta_char(out: &mut String, c: char, whitespace: &mut bool) {
    if c.is_whitespace() {
        *whitespace = !out.is_empty();
    } else {
        if *whitespace {
            out.push(' ');
            *whitespace = false;
        }
        out.push(c);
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

fn is_supported_image_href(href: &str) -> bool {
    has_extension(href, &[".jpg", ".jpeg", ".png", ".gif"])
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

    use core::cell::Cell;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::string::{String, ToString};
    use std::vec::Vec;

    use super::*;
    use crate::doc::structured::StructuredDocument;
    use crate::doc::Document;
    use crate::test_support::MemStorage;

    struct CountingAllocator;

    const COUNT: u8 = 1;
    const REFUSE_NEXT: u8 = 2;

    std::thread_local! {
        static ALLOC_MODE: Cell<u8> = const { Cell::new(0) };
        static REFUSED_LAYOUT: Cell<bool> = const { Cell::new(false) };
        static REFUSE_LAYOUT: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
    }
    static PATH_ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

    fn allocation_mode() -> u8 {
        ALLOC_MODE.with(|mode| {
            let current = mode.get();
            if current == REFUSE_NEXT {
                mode.set(0);
            }
            current
        })
    }

    fn refuse_layout(layout: Layout) -> bool {
        REFUSE_LAYOUT.with(|target| {
            if target.get() == Some((layout.size(), layout.align())) {
                target.set(None);
                REFUSED_LAYOUT.with(|refused| refused.set(true));
                true
            } else {
                false
            }
        })
    }

    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let mode = allocation_mode();
            if mode == REFUSE_NEXT || refuse_layout(layout) {
                return core::ptr::null_mut();
            }
            let ptr = unsafe { System.alloc(layout) };
            if mode == COUNT && !ptr.is_null() {
                PATH_ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            }
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) };
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            let mode = allocation_mode();
            if mode == REFUSE_NEXT {
                return core::ptr::null_mut();
            }
            let ptr = unsafe { System.realloc(ptr, layout, size) };
            if mode == COUNT && !ptr.is_null() {
                PATH_ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            }
            ptr
        }
    }

    #[global_allocator]
    static ALLOCATOR: CountingAllocator = CountingAllocator;

    pub(crate) fn count_allocations<T>(f: impl FnOnce() -> T) -> (T, usize) {
        PATH_ALLOCATIONS.store(0, Ordering::Relaxed);
        ALLOC_MODE.with(|mode| mode.set(COUNT));
        let value = f();
        ALLOC_MODE.with(|mode| mode.set(0));
        (value, PATH_ALLOCATIONS.load(Ordering::Relaxed))
    }

    pub(crate) fn with_refused_next<T>(f: impl FnOnce() -> T) -> T {
        ALLOC_MODE.with(|mode| mode.set(REFUSE_NEXT));
        let value = f();
        ALLOC_MODE.with(|mode| mode.set(0));
        value
    }

    pub(crate) fn with_refused_layout<T>(layout: Layout, f: impl FnOnce() -> T) -> (T, bool) {
        REFUSED_LAYOUT.with(|refused| refused.set(false));
        REFUSE_LAYOUT.with(|target| target.set(Some((layout.size(), layout.align()))));
        let value = f();
        REFUSE_LAYOUT.with(|target| target.set(None));
        (value, REFUSED_LAYOUT.with(Cell::get))
    }

    /// Build a minimal but real EPUB (STORE + DEFLATE entries, valid central
    /// directory) with the given content documents in spine order. Shared with
    /// the cache-builder tests in [`super::super`].
    pub(crate) fn build_epub(sections: &[(&str, &str)]) -> Vec<u8> {
        build_epub_with_entries("", sections, &[])
    }

    /// Run `chunks` through a fresh reassembler, collecting everything emitted.
    fn reassemble(chunks: &[&[u8]]) -> String {
        let mut utf8 = Utf8Reassembler::new();
        let mut out = String::new();
        for chunk in chunks {
            assert!(utf8.feed(chunk, &mut |text| out.push_str(text)));
        }
        utf8.finish();
        out
    }

    #[test]
    fn reassembler_joins_a_character_split_across_chunks() {
        // A 4-byte character (🎈) split across three feeds.
        let bytes = "a🎈b".as_bytes();
        assert_eq!(
            reassemble(&[&bytes[..2], &bytes[2..4], &bytes[4..]]),
            "a🎈b"
        );
    }

    #[test]
    fn reassembler_emits_whole_valid_chunks_borrowed() {
        assert_eq!(reassemble(&[b"hello ", "wörld".as_bytes()]), "hello wörld");
    }

    #[test]
    fn reassembler_skips_an_invalid_sequence_mid_chunk() {
        assert_eq!(reassemble(&[b"a\xFF\xFEb"]), "ab");
    }

    #[test]
    fn reassembler_drops_an_incomplete_trailing_character_at_finish() {
        // The stream ends mid-character: the fragment must not leak as text.
        let bytes = "a🎈".as_bytes();
        assert_eq!(reassemble(&[&bytes[..3]]), "a");
    }

    #[test]
    fn refused_section_base_allocation_is_recoverable() {
        let epub = build_epub(&[("chapter", "<p>text</p>")]);
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &epub);
        let mut pool = crate::book::inflate::InflatePool::new();
        let book = crate::book::drive(Epub::open("/book.epub", &mut storage, &mut pool))
            .expect("valid EPUB");

        let layout = Layout::array::<u8>(3).expect("OPS layout");
        let (section, refused) = with_refused_layout(layout, || {
            crate::book::drive(book.section_text(0, &mut storage, &mut pool))
        });
        assert!(
            refused,
            "test allocator did not see the section base layout"
        );
        assert!(matches!(section, Err(EpubError::OutOfMemory)));
    }

    #[test]
    fn reassembler_recovers_after_junk_that_looked_like_a_prefix() {
        // 0xF0 opens a 4-byte sequence, but what follows is ASCII: the junk
        // is dropped (with the one byte consumed while probing it) and the
        // stream continues.
        assert_eq!(reassemble(&[b"\xF0", b"abcd"]), "bcd");
    }

    /// Like [`build_epub`], with extra binary entries (images) stored under
    /// `OPS/` alongside the content documents.
    pub(crate) fn build_epub_with_images(
        sections: &[(&str, &str)],
        images: &[(&str, &[u8])],
    ) -> Vec<u8> {
        build_epub_with_entries("", sections, images)
    }

    /// Like [`build_epub`], with an OPF `<metadata>` block declaring the
    /// Dublin Core title and creator.
    pub(crate) fn build_epub_titled(
        title: &str,
        author: &str,
        sections: &[(&str, &str)],
    ) -> Vec<u8> {
        let metadata = std::format!(
            "<metadata><dc:title>{title}</dc:title>\
             <dc:creator>{author}</dc:creator></metadata>"
        );
        build_epub_with_entries(&metadata, sections, &[])
    }

    /// The shared EPUB builder: `metadata` is a raw OPF block (or empty),
    /// `images` are extra binary entries stored under `OPS/`.
    fn build_epub_with_entries(
        metadata: &str,
        sections: &[(&str, &str)],
        images: &[(&str, &[u8])],
    ) -> Vec<u8> {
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
        for (name, bytes) in images {
            entries.push((std::format!("OPS/{name}"), bytes.to_vec()));
        }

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
            "<package>{metadata}<manifest>{manifest}</manifest><spine>{spine}</spine></package>"
        );
        entries.push(("OPS/content.opf".into(), opf.into_bytes()));

        let refs: Vec<(&str, &[u8])> = entries
            .iter()
            .map(|(n, d)| (n.as_str(), d.as_slice()))
            .collect();
        super::zip::tests::build_zip(&refs)
    }

    fn build_package(mimetype: Option<&[u8]>, opf: &str, resources: &[(&str, &[u8])]) -> Vec<u8> {
        let mut entries: Vec<(&str, &[u8])> = Vec::new();
        if let Some(mimetype) = mimetype {
            entries.push((MIMETYPE, mimetype));
        }
        entries.push((
            CONTAINER,
            b"<container><rootfiles><rootfile full-path='OPS/content.opf'/></rootfiles></container>",
        ));
        entries.push(("OPS/content.opf", opf.as_bytes()));
        entries.extend_from_slice(resources);
        super::zip::tests::build_zip(&entries)
    }

    /// FNV-1a over a byte string — the image content id is this over the
    /// archive entry name (`zip::name_hash`, private), and the reader's
    /// backfill is handed exactly that id.
    fn fnv1a(s: &str) -> u32 {
        let mut hash: u32 = 0x811c_9dc5;
        for byte in s.bytes() {
            hash ^= u32::from(byte);
            hash = hash.wrapping_mul(0x0100_0193);
        }
        hash
    }

    #[test]
    fn backfill_image_re_decodes_a_dropped_image_by_id() {
        // The reader's post-decode recovery for an image the fragmented cold
        // decode dropped (#53): it knows the image only by its content id (the
        // name hash, from the cached block record), so backfill finds the
        // source in the archive by that hash — no OPF, no name — and writes
        // the `.fim` the decode never managed to.
        let jpeg = std::fs::read(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../testdata/images/flat-white-64x48.jpg"),
        )
        .expect("jpeg fixture");
        // Two entries so both source paths are covered: `build_zip` stores
        // even indices and DEFLATEs odd ones — mimetype[0], container[1],
        // cover[2]=STORE, fig[3]=DEFLATE.
        let epub = build_epub_with_entries(
            "",
            &[("s", "<img src=\"cover.jpg\"/><img src=\"fig.jpg\"/>")],
            &[("cover.jpg", &jpeg), ("fig.jpg", &jpeg)],
        );
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &epub);
        let mut pool = crate::book::inflate::InflatePool::new();
        let cache = "/cache";

        for name in ["OPS/cover.jpg", "OPS/fig.jpg"] {
            let id = ImageId::from_source(fnv1a(name), false);
            let fim = image::fim_path(cache, id);
            assert!(
                image::stored_dims(&fim, &mut storage).is_none(),
                "{name}: no .fim before the backfill"
            );
            assert_eq!(
                backfill_image("/book.epub", cache, 480, id, &mut pool, &mut storage),
                Backfill::Ok,
                "{name}: backfill decodes it by id"
            );
            assert!(
                image::stored_dims(&fim, &mut storage).is_some(),
                "{name}: the .fim now exists"
            );
        }

        // Already decoded: idempotent, still reports Ok without redoing.
        let id = ImageId::from_source(fnv1a("OPS/cover.jpg"), false);
        assert_eq!(
            backfill_image("/book.epub", cache, 480, id, &mut pool, &mut storage),
            Backfill::Ok
        );

        // An id no entry hashes to fails cleanly — NotIndexed, no panic, no file.
        let bogus = ImageId::from_raw(0xDEAD_BEEF);
        assert_eq!(
            backfill_image("/book.epub", cache, 480, bogus, &mut pool, &mut storage),
            Backfill::NotIndexed
        );
        assert!(image::stored_dims(&image::fim_path(cache, bogus), &mut storage).is_none());
    }

    /// Build an EPUB whose manifest lists a stylesheet (`css`), so the full
    /// external-CSS path is exercised: manifest → read the sheet → emphasis map
    /// → styled runs.
    fn build_epub_with_css(css: &str, bodies: &[&str]) -> Vec<u8> {
        let container = "<?xml version=\"1.0\"?><container><rootfiles>\
            <rootfile full-path=\"OPS/content.opf\"/></rootfiles></container>";
        let mut manifest =
            String::from("<item id=\"css0\" href=\"style.css\" media-type=\"text/css\"/>");
        let mut spine = String::new();
        let mut docs = Vec::new();
        for (i, body) in bodies.iter().enumerate() {
            manifest.push_str(&std::format!(
                "<item id=\"s{i}\" href=\"s{i}.xhtml\" \
                 media-type=\"application/xhtml+xml\"/>"
            ));
            spine.push_str(&std::format!("<itemref idref=\"s{i}\"/>"));
            docs.push((
                std::format!("OPS/s{i}.xhtml"),
                std::format!("<html>{body}</html>").into_bytes(),
            ));
        }
        let opf = std::format!(
            "<package><manifest>{manifest}</manifest><spine>{spine}</spine></package>"
        );
        let mut entries = std::vec![
            ("mimetype".to_string(), b"application/epub+zip".to_vec()),
            (
                "META-INF/container.xml".to_string(),
                container.as_bytes().to_vec(),
            ),
            ("OPS/content.opf".to_string(), opf.into_bytes()),
            ("OPS/style.css".to_string(), css.as_bytes().to_vec()),
        ];
        entries.extend(docs);
        let refs: Vec<(&str, &[u8])> = entries
            .iter()
            .map(|(name, data)| (name.as_str(), data.as_slice()))
            .collect();
        super::zip::tests::build_zip(&refs)
    }

    /// The `(text, style)` runs of the first block of one section.
    fn first_block_runs_at(
        epub: &Epub,
        idx: usize,
        storage: &mut MemStorage,
    ) -> Vec<(String, crate::doc::InlineStyle)> {
        let mut records = Vec::new();
        let mut pool = crate::book::inflate::InflatePool::new();
        let mut section =
            crate::book::drive(epub.section_text(idx, storage, &mut pool)).expect("section");
        while crate::book::drive(section.pump(storage, &mut pool, &mut records)).expect("pump")
            == StepState::More
        {}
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
        let doc = p.finish().expect("parse");
        assert_eq!(doc.items.len(), 1, "one content item");
        assert_eq!(doc.idrefs, std::vec!["s0".to_string()]);
        assert_eq!(
            doc.css_hrefs,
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
                &["<body><p>plain <span class=\"i\">slanted</span></p></body>"],
            ),
        );
        let epub = crate::book::drive(Epub::open(
            "/book.epub",
            &mut storage,
            &mut crate::book::inflate::InflatePool::new(),
        ))
        .expect("open");
        assert_eq!(
            epub.rule_count(),
            1,
            "the linked stylesheet's rule was parsed"
        );
        assert_eq!(
            first_block_runs_at(&epub, 0, &mut storage),
            std::vec![
                ("plain ".to_string(), InlineStyle::PLAIN),
                ("slanted".to_string(), InlineStyle::ITALIC),
            ]
        );
    }

    #[test]
    fn section_local_emphasis_does_not_leak_to_the_next_section() {
        use crate::doc::InlineStyle;
        let mut storage = MemStorage::default();
        storage.seed(
            "/book.epub",
            &build_epub_with_css(
                ".base { font-weight: bold }",
                &[
                    "<head><style>.local { font-style: italic }</style></head>\
                     <body><p><span class=\"base\">base</span> \
                     <span class=\"local\">local</span></p></body>",
                    "<body><p><span class=\"base\">base</span> \
                     <span class=\"local\">plain</span></p></body>",
                ],
            ),
        );
        let epub = crate::book::drive(Epub::open(
            "/book.epub",
            &mut storage,
            &mut crate::book::inflate::InflatePool::new(),
        ))
        .expect("open");

        assert_eq!(
            first_block_runs_at(&epub, 0, &mut storage),
            std::vec![
                ("base".to_string(), InlineStyle::BOLD),
                (" ".to_string(), InlineStyle::PLAIN),
                ("local".to_string(), InlineStyle::ITALIC),
            ]
        );
        assert_eq!(
            first_block_runs_at(&epub, 1, &mut storage),
            std::vec![
                ("base".to_string(), InlineStyle::BOLD),
                (" plain".to_string(), InlineStyle::PLAIN),
            ]
        );
    }

    #[test]
    fn stylesheet_heavy_section_opens_do_not_allocate_for_emphasis() {
        const SECTIONS: usize = 24;
        const RULES: usize = 96;

        let mut css = String::new();
        for i in 0..RULES {
            css.push_str(&std::format!(".rule-{i}{{font-style:italic}}"));
        }
        let bodies = std::vec!["<body><p>plain</p></body>"; SECTIONS];
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &build_epub_with_css(&css, &bodies));
        let mut pool = crate::book::inflate::InflatePool::new();
        let epub =
            crate::book::drive(Epub::open("/book.epub", &mut storage, &mut pool)).expect("open");
        assert_eq!(epub.rule_count(), RULES);

        let ((), allocations) = count_allocations(|| {
            for idx in 0..SECTIONS {
                let section = crate::book::drive(epub.section_text(idx, &mut storage, &mut pool))
                    .expect("section");
                section.reclaim(&mut pool);
            }
        });

        assert_eq!(
            allocations,
            SECTIONS * 2,
            "only the archive path and section base allocate per open"
        );
    }

    /// Decode the whole book to one string of block texts (in reading order):
    /// pump every section to block records, then read them back through the real
    /// [`StructuredDocument`], joining each block's text with a newline.
    fn full_text(epub: &Epub, storage: &mut MemStorage) -> String {
        let mut records = Vec::new();
        for idx in 0..epub.section_count() {
            let mut pool = crate::book::inflate::InflatePool::new();
            let mut section =
                crate::book::drive(epub.section_text(idx, storage, &mut pool)).expect("section");
            while crate::book::drive(section.pump(storage, &mut pool, &mut records)).expect("pump")
                == StepState::More
            {}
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
        let epub = crate::book::drive(Epub::open(
            "/book.epub",
            &mut storage,
            &mut crate::book::inflate::InflatePool::new(),
        ))
        .expect("open epub");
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
    fn mimetype_accepts_valid_and_missing_legacy_entries_but_rejects_bad_data() {
        let opf = "<package><manifest><item id='s' href='s.xhtml'/></manifest>\
                   <spine><itemref idref='s'/></spine></package>";
        let resources = [("OPS/s.xhtml", b"<p>Readable.</p>".as_slice())];
        for (mimetype, valid) in [
            (Some(EPUB_MIMETYPE), true),
            (None, true),
            (Some(b"application/epub+zip\n".as_slice()), false),
            (Some(b"application/zip".as_slice()), false),
        ] {
            let mut storage = MemStorage::default();
            storage.seed("/book.epub", &build_package(mimetype, opf, &resources));
            let result = crate::book::drive(Epub::open(
                "/book.epub",
                &mut storage,
                &mut crate::book::inflate::InflatePool::new(),
            ));
            if valid {
                assert!(result.is_ok(), "mimetype: {mimetype:?}");
            } else {
                assert!(matches!(result, Err(EpubError::InvalidMimetype)));
            }
        }
    }

    #[test]
    fn nonlinear_spine_items_are_omitted_from_normal_reading_order() {
        let opf = "<package><manifest>\
            <item id='one' href='one.xhtml'/><item id='notes' href='notes.xhtml'/>\
            <item id='two' href='two.xhtml'/></manifest><spine>\
            <itemref idref='one'/><itemref idref='notes' linear='no'/>\
            <itemref idref='two'/></spine></package>";
        let resources = [
            ("OPS/one.xhtml", b"<p>One.</p>".as_slice()),
            ("OPS/notes.xhtml", b"<p>Auxiliary.</p>".as_slice()),
            ("OPS/two.xhtml", b"<p>Two.</p>".as_slice()),
        ];
        let mut storage = MemStorage::default();
        storage.seed(
            "/book.epub",
            &build_package(Some(EPUB_MIMETYPE), opf, &resources),
        );
        let epub = crate::book::drive(Epub::open(
            "/book.epub",
            &mut storage,
            &mut crate::book::inflate::InflatePool::new(),
        ))
        .expect("open");

        assert_eq!(epub.section_count(), 2);
        let text = full_text(&epub, &mut storage);
        assert!(text.contains("One.") && text.contains("Two."));
        assert!(!text.contains("Auxiliary."), "got: {text:?}");
    }

    #[test]
    fn streamed_manifest_fallbacks_select_xhtml_and_supported_images() {
        let mut manifest = String::from(
            "<item id='png' href='cover.png' media-type='image/png'/>\
             <item id='chapter' href='chapter.xhtml' media-type='application/xhtml+xml'/>",
        );
        for index in 0..1800 {
            manifest.push_str(&std::format!(
                "<item id='unused{index}' href='unused{index}.bin'/>"
            ));
        }
        manifest.push_str(
            "<item id='foreign-doc' href='chapter.bin' fallback='chapter'/>\
             <item id='foreign-cover' href='cover.avif' fallback='png'/>\
             <item id='foreign-image' href='cover.webp' fallback='png'/>",
        );
        let opf = std::format!(
            "<package><manifest>{manifest}</manifest><spine>\
             <itemref idref='foreign-doc'/><itemref idref='foreign-cover'/>\
             </spine></package>"
        );
        assert!(
            opf.len() > SMALL_CAP,
            "fixture must exceed the small-read cap"
        );
        let resources = [
            (
                "OPS/chapter.xhtml",
                b"<p>Fallback chapter.</p><img src='cover.webp'/>".as_slice(),
            ),
            ("OPS/cover.png", b"png".as_slice()),
        ];
        let mut storage = MemStorage::default();
        storage.seed(
            "/book.epub",
            &build_package(Some(EPUB_MIMETYPE), &opf, &resources),
        );
        let mut pool = crate::book::inflate::InflatePool::new();
        let epub = crate::book::drive(Epub::open("/book.epub", &mut storage, &mut pool))
            .expect("open streamed package");

        assert_eq!(epub.section_count(), 2);
        assert_eq!(
            epub.image_name("OPS", "cover.webp").as_deref(),
            Some("OPS/cover.png")
        );
        assert!(full_text(&epub, &mut storage).contains("Fallback chapter."));

        let mut section = crate::book::drive(epub.section_text(1, &mut storage, &mut pool))
            .expect("image fallback section");
        let mut records = Vec::new();
        assert_eq!(
            crate::book::drive(section.pump(&mut storage, &mut pool, &mut records))
                .expect("pump image"),
            StepState::More
        );
        let images = section.take_images();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].href, "OPS/cover.png");
    }

    #[test]
    fn malformed_fallback_references_are_skipped_without_losing_valid_spine() {
        let opf = "<package><manifest>\
            <item id='valid' href='valid.xhtml'/>\
            <item id='a' href='a.bin' fallback='b'/>\
            <item id='b' href='b.bin' fallback='a'/>\
            <item id='ghost' href='ghost.bin' fallback='missing'/>\
            </manifest><spine><itemref idref='valid'/><itemref idref='a'/>\
            <itemref idref='ghost'/><itemref idref='absent'/></spine></package>";
        let resources = [("OPS/valid.xhtml", b"<p>Still readable.</p>".as_slice())];
        let mut storage = MemStorage::default();
        storage.seed(
            "/book.epub",
            &build_package(Some(EPUB_MIMETYPE), opf, &resources),
        );
        let epub = crate::book::drive(Epub::open(
            "/book.epub",
            &mut storage,
            &mut crate::book::inflate::InflatePool::new(),
        ))
        .expect("valid section survives");

        assert_eq!(epub.section_count(), 1);
        assert!(full_text(&epub, &mut storage).contains("Still readable."));
    }

    #[test]
    fn resolve_normalizes_relative_hrefs() {
        assert_eq!(
            resolve("OPS", "c01.xhtml").as_deref(),
            Some("OPS/c01.xhtml")
        );
        assert_eq!(
            resolve("OPS/text", "../images/../c01.xhtml").as_deref(),
            Some("OPS/c01.xhtml")
        );
        assert_eq!(resolve("", "/cover.xhtml").as_deref(), Some("cover.xhtml"));
        assert_eq!(
            resolve("OPS/text", "%2e%2e/images/%E2%82%AC.png#page").as_deref(),
            Some("OPS/images/€.png")
        );
        assert_eq!(
            resolve("OPS", "a%2Fb/./c.png").as_deref(),
            Some("OPS/a/b/c.png")
        );
        assert_eq!(resolve("OPS", "%FF.png").as_deref(), Some("OPS/%FF.png"));
        assert_eq!(resolve("OPS", "a%2Fb/%FF/..").as_deref(), Some("OPS/a%2Fb"));
    }

    #[test]
    fn navigation_fragment_hashes_percent_decoded_ids() {
        assert_eq!(
            fragment_hash("chapter.xhtml#part%2Dtwo"),
            Some(crate::book::fnv32(b"part-two"))
        );
        assert_eq!(fragment_hash("chapter.xhtml"), None);
        assert_eq!(fragment_hash("chapter.xhtml#"), None);
    }

    #[test]
    fn image_dense_path_resolution_allocates_once_per_image() {
        const IMAGES: usize = 128;
        let hrefs: Vec<String> = (0..IMAGES)
            .map(|index| std::format!("../images/./equation%20{index}.png#answer"))
            .collect();
        let mut paths = Vec::with_capacity(IMAGES);

        let ((), allocations) = count_allocations(|| {
            for href in &hrefs {
                paths.push(resolve("OPS/text", href));
            }
        });

        assert!(paths.iter().all(Option::is_some));
        assert_eq!(
            allocations, IMAGES,
            "each image keeps its one final owned path and allocates nothing temporary"
        );
    }

    #[test]
    fn refused_image_path_allocation_drops_only_that_path() {
        let path = with_refused_next(|| resolve("OPS/text", "../images/cover.png"));
        assert!(path.is_none());
    }

    #[test]
    fn find_opf_pulls_the_rootfile_path() {
        let container = b"<container><rootfiles><rootfile full-path='OEBPS/pkg.opf' \
            media-type='application/oebps-package+xml'/></rootfiles></container>";
        assert_eq!(find_opf(container), Some("OEBPS/pkg.opf"));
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
    fn refused_nested_item_string_keeps_existing_items() {
        let mut parser = OpfParser::new();
        parser.tag("item id=\"keep\" href=\"keep.xhtml\"");
        parser.items.try_reserve(1).expect("spare outer capacity");

        let href = "refused-item.xhtml";
        let body = std::format!("item id=\"next\" href=\"{href}\"");
        let layout = Layout::array::<u8>(href.len()).expect("layout");
        let ((), refused) = with_refused_layout(layout, || parser.tag(&body));

        assert!(refused);
        assert!(parser.out_of_memory);
        assert_eq!(parser.items.len(), 1);
        assert_eq!(parser.items[0].id, "keep");
        assert_eq!(parser.items[0].href, "keep.xhtml");
    }

    #[test]
    fn refused_nested_css_href_and_idref_are_recoverable() {
        let cases = [
            ("item href=\"refused-sheet.css\"", "refused-sheet.css"),
            ("itemref idref=\"refused-spine\"", "refused-spine"),
        ];
        for (body, value) in cases {
            let mut parser = OpfParser::new();
            parser.css_hrefs.try_reserve(1).expect("outer CSS capacity");
            parser.idrefs.try_reserve(1).expect("outer spine capacity");

            let layout = Layout::array::<u8>(value.len()).expect("layout");
            let ((), refused) = with_refused_layout(layout, || parser.tag(body));

            assert!(refused, "{body}");
            assert!(parser.out_of_memory, "{body}");
            assert!(parser.css_hrefs.is_empty(), "{body}");
            assert!(parser.idrefs.is_empty(), "{body}");
        }
    }

    #[test]
    fn refused_metadata_decode_keeps_existing_fields() {
        let mut parser = OpfParser::new();
        parser.meta.title = Some("Kept title".to_string());
        parser.begin_capture(MetaField::Author, "dc:creator");
        let raw = "Refused Author";
        parser.capture_text(raw);

        let layout = Layout::array::<u8>(raw.len()).expect("layout");
        let ((), refused) = with_refused_layout(layout, || parser.tag("/dc:creator"));

        assert!(refused);
        assert!(parser.out_of_memory);
        assert_eq!(parser.meta.title.as_deref(), Some("Kept title"));
        assert_eq!(parser.meta.author, None);
    }

    #[test]
    fn a_non_epub_is_rejected() {
        let mut storage = MemStorage::default();
        storage.seed("/x.epub", b"definitely not a zip");
        assert!(matches!(
            crate::book::drive(Epub::open(
                "/x.epub",
                &mut storage,
                &mut crate::book::inflate::InflatePool::new()
            )),
            Err(EpubError::Zip(_))
        ));
    }

    /// Parse a whole OPF string and return its metadata.
    fn meta_of(opf: &str) -> BookMeta {
        let mut p = OpfParser::new();
        p.push(opf);
        p.finish().expect("parse").meta
    }

    #[test]
    fn opf_metadata_title_and_creator_are_captured() {
        let meta = meta_of(
            "<package><metadata>\
             <dc:title>Roses &amp; Thorns</dc:title>\
             <dc:creator opf:role=\"aut\">R. Q. Fixture</dc:creator>\
             </metadata><manifest/></package>",
        );
        assert_eq!(meta.title.as_deref(), Some("Roses & Thorns"));
        assert_eq!(meta.author.as_deref(), Some("R. Q. Fixture"));
    }

    #[test]
    fn opf_metadata_collapses_pretty_printed_whitespace() {
        let meta = meta_of(
            "<package><metadata><dc:title>\n      A Long\n      Wrapped   Name\n  </dc:title></metadata></package>",
        );
        assert_eq!(meta.title.as_deref(), Some("A Long Wrapped Name"));
    }

    #[test]
    fn opf_metadata_first_creator_wins() {
        let meta = meta_of(
            "<package><metadata>\
             <dc:creator>The Author</dc:creator>\
             <dc:creator>The Illustrator</dc:creator>\
             </metadata></package>",
        );
        assert_eq!(meta.author.as_deref(), Some("The Author"));
    }

    #[test]
    fn opf_metadata_survives_arbitrary_chunk_splits() {
        let opf = "<package><metadata><dc:title>Split Right Through</dc:title>\
                   <dc:creator>Chunk Ed</dc:creator></metadata></package>";
        // Feed in 3-byte chunks so tags *and* text split mid-way.
        let mut p = OpfParser::new();
        let bytes = opf.as_bytes();
        let mut at = 0;
        while at < bytes.len() {
            let end = (at + 3).min(bytes.len());
            let chunk = bytes.get(at..end).expect("in range");
            p.push(core::str::from_utf8(chunk).expect("ascii"));
            at = end;
        }
        let meta = p.finish().expect("parse").meta;
        assert_eq!(meta.title.as_deref(), Some("Split Right Through"));
        assert_eq!(meta.author.as_deref(), Some("Chunk Ed"));
    }

    #[test]
    fn opf_without_metadata_yields_none() {
        let meta =
            meta_of("<package><manifest><item id=\"a\" href=\"a.xhtml\"/></manifest></package>");
        assert_eq!(meta, BookMeta::default());
    }

    #[test]
    fn opf_empty_or_self_closing_title_stays_none() {
        assert_eq!(
            meta_of("<package><metadata><dc:title></dc:title></metadata></package>").title,
            None
        );
        assert_eq!(
            meta_of("<package><metadata><dc:title/></metadata></package>").title,
            None
        );
        assert_eq!(
            meta_of("<package><metadata><dc:title>   </dc:title></metadata></package>").title,
            None
        );
    }

    #[test]
    fn opf_metadata_capture_is_bounded() {
        let long = "x".repeat(4 * MAX_META_TEXT);
        let opf = std::format!(
            "<package><metadata><dc:title>{long}</dc:title></metadata>\
             <manifest><item id=\"s0\" href=\"s0.xhtml\"/></manifest></package>"
        );
        let mut p = OpfParser::new();
        p.push(&opf);
        let doc = p.finish().expect("parse");
        let title = doc.meta.title.expect("truncated, not dropped");
        assert!(title.len() <= MAX_META_TEXT, "bounded: {}", title.len());
        // Parsing carried on past the oversized element.
        assert_eq!(doc.items.len(), 1, "manifest still parsed");
    }

    #[test]
    fn read_meta_extracts_title_and_author_from_a_real_epub() {
        let mut storage = MemStorage::default();
        storage.seed(
            "/book.epub",
            &build_epub_titled(
                "A Study Of Fixtures",
                "F. Q. Author",
                &[("s", "<p>Body.</p>")],
            ),
        );
        let meta = read_meta("/book.epub", &mut storage).expect("read meta");
        assert_eq!(meta.title.as_deref(), Some("A Study Of Fixtures"));
        assert_eq!(meta.author.as_deref(), Some("F. Q. Author"));
    }

    #[test]
    fn epub_open_carries_the_metadata() {
        let mut storage = MemStorage::default();
        storage.seed(
            "/book.epub",
            &build_epub_titled("Carried Along", "By Hand", &[("s", "<p>Body.</p>")]),
        );
        let epub = crate::book::drive(Epub::open(
            "/book.epub",
            &mut storage,
            &mut crate::book::inflate::InflatePool::new(),
        ))
        .expect("open");
        assert_eq!(epub.meta().title.as_deref(), Some("Carried Along"));
        assert_eq!(epub.meta().author.as_deref(), Some("By Hand"));
    }
}
