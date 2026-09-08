//! The image decode/dither stage: from an EPUB's JPEG/PNG/GIF bytes to the packed
//! 4-level gray pixel files ([`GrayImage`]) the renderer blits.
//!
//! The pipeline is one streaming pass — decode a row of luminance, box-average
//! it down to the target width, ordered-dither each completed target row to the
//! four [`Ink`](crate::render::Ink) tones, pack it 2bpp, and append it to the
//! `.fim` file in bounded batches — so no stage ever holds a full-resolution
//! frame *or* the packed output whole. Peak scratch is the input pull buffer,
//! the decoder's row window, and one flush batch, regardless of image size;
//! anything that still cannot allocate surfaces as an error and the book simply
//! shows that image as a placeholder.
//!
//! Input is equally streaming: a STOREd ZIP entry pulls straight from storage
//! ([`Source::File`]), and a DEFLATEd one inflates through a bounded window as
//! it is pulled ([`Source::Deflated`]) — a multi-megabyte chart never sits in
//! RAM compressed *or* decompressed.
//!
//! Format support mirrors what real EPUBs carry: sequential/progressive JPEG
//! ([`jpeg`], luma-only), PNG including Adam7 ([`png`]), and the first GIF
//! frame ([`gif`]). Anything else is [`ImageError::Unsupported`], which the
//! cache builder degrades without failing the book.
//!
//! On-disk, a decoded image is a `.fim` file in a bucket of the book's cache
//! directory (`<CACHE_DIR>/<key>/<n>/<id>.fim`, see [`bucket_dir`]): a 6-byte
//! header (`b"F"`, version, width,
//! height, little-endian u16s) followed by the packed rows — exactly the buffer
//! [`GrayImage::new`] wraps.

mod gif;
pub(crate) mod jpeg;
mod png;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use ferris_hal::{Storage, StorageError};
use miniz_oxide::inflate::stream::{inflate, InflateState};
use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};

use crate::doc::{ImageId, ImageRef};
use crate::render::{GrayImage, ToneMap};

use super::StepState;

/// Why an image could not be decoded. Every variant degrades to "this image
/// renders as nothing / a placeholder" — an image never fails a book.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageError {
    /// A format or feature outside the supported set (an unknown magic number,
    /// exotic JPEG sampling, WebP, SVG).
    Unsupported,
    /// The byte stream is not a valid image (truncated, corrupt).
    Corrupt,
    /// The image exceeds the size caps ([`MAX_SRC_WIDTH`], header dimensions).
    TooLarge,
    /// A buffer could not be allocated within the free heap.
    OutOfMemory,
    /// The underlying storage failed while pulling or writing bytes.
    Storage,
}

impl From<StorageError> for ImageError {
    fn from(_: StorageError) -> Self {
        Self::Storage
    }
}

impl From<alloc::collections::TryReserveError> for ImageError {
    fn from(_: alloc::collections::TryReserveError) -> Self {
        Self::OutOfMemory
    }
}

/// Where an image's raw (compressed) bytes come from.
pub enum Source {
    /// A byte range of a file on storage — a STOREd ZIP entry, read straight
    /// through [`Storage::read_at`] without buffering.
    File { path: String, offset: u64, len: u64 },
    /// A DEFLATEd ZIP entry: `len` compressed bytes at `offset`, inflated
    /// through a bounded window as the decoder pulls.
    Deflated { path: String, offset: u64, len: u64 },
}

/// Decode the image in `source`, dither it to 4-level gray scaled down (never
/// up) to at most `max_width` pixels wide, and stream the result to the `.fim`
/// file at `path` (replacing any previous content). Returns the stored
/// dimensions. On error a partial file may remain — [`stored_dims`] refuses it,
/// so a later build retries instead of trusting it.
///
/// This drives an [`ImageBuild`] to completion in one call. Production code
/// (the cache builder) drives the build one bounded slice at a time instead to
/// stay responsive, so this whole-decode driver is the *test* entry point.
#[cfg(test)]
pub fn store(
    source: Source,
    storage: &mut dyn Storage,
    max_width: u32,
    path: &str,
) -> Result<(u16, u16), ImageError> {
    let mut pool = crate::book::inflate::InflatePool::new();
    let mut build = ImageBuild::new(source, storage, max_width, path, &mut pool)?;
    while build.step(storage, &mut pool)? == StepState::More {}
    let dims = build.dims();
    build.reclaim(&mut pool);
    Ok(dims)
}

/// The dimensions an image would be stored at, from its headers alone — no
/// decoder state is built and nothing is written. The cache builder records
/// images with this and defers the real decode, so a queue of pending images
/// costs strings, not inflate windows.
pub fn probe_dims(
    source: Source,
    storage: &mut dyn Storage,
    max_width: u32,
    pool: &mut crate::book::inflate::InflatePool,
) -> Result<(u16, u16), ImageError> {
    let mut reader = ByteReader::new(source, pool)?;
    // The window goes back on every exit path — probes run per image
    // reference and must not bleed the pool dry.
    let probed = (|| {
        let (src_w, src_h) = match reader.peek2(storage)? {
            [0xFF, 0xD8] => jpeg::probe(&mut reader, storage)?,
            [0x89, b'P'] => png::probe(&mut reader, storage)?,
            [b'G', b'I'] => gif::probe(&mut reader, storage)?,
            _ => return Err(ImageError::Unsupported),
        };
        scaled_dims(src_w, src_h, max_width)
    })();
    reader.reclaim(pool);
    probed
}

/// Warm the pool's spare JPEG build box while the heap is whole (session
/// start), so no JPEG job ever has to allocate its ~4.4 KB box against the
/// fragmented decode heap. This is *not* optional polish: the box is 4.4 KB
/// *contiguous*, and mid-decode the heap deterministically has no hole that
/// large (the #53 trough). Without the warm, the first JPEG job — a
/// cover-image book's section 0 — fails its box, and because the pool only
/// fills from a *successful* job's give-back, every later JPEG fails too:
/// the whole book loses its images. Warming carves the box before any
/// fragmentation, so it always exists and every job reuses it.
///
/// Best-effort, like the rest of [`warm_pool`](crate::book::warm_pool): a
/// failed warm (heap already too tight at open — rare) leaves each job to the
/// fallible [`try_boxed`] path.
pub(crate) fn warm_jpeg_build(pool: &mut crate::book::inflate::InflatePool) {
    if let Ok(spare) = try_boxed(jpeg::JpegBuild::empty()) {
        pool.give_jpeg_build(spare);
    }
}

/// Fallibly box a decoder build stage. The JPEG build carries its Huffman
/// tables inline — a ~4.4 KB `Box` on device — and boxing it infallibly was
/// the allocation the on-device tracer pinned under every captured #53
/// panic: a JPEG job starting at the decode trough.
fn try_boxed<T>(value: T) -> Result<Box<T>, ImageError> {
    crate::book::try_boxed_with(|| value).ok_or_else(|| {
        crate::book::inflate::mark_sized(36, core::mem::size_of::<T>());
        ImageError::OutOfMemory
    })
}

/// The stored (scaled-down, never up) dimensions for a source image, with the
/// output height capped (aspect kept). Shared by the probe and the writer so
/// the record's dims always match the decoded `.fim`.
fn scaled_dims(src_w: usize, src_h: usize, max_width: u32) -> Result<(u16, u16), ImageError> {
    if src_w == 0 || src_h == 0 {
        return Err(ImageError::Corrupt);
    }
    if src_w > MAX_SRC_WIDTH {
        return Err(ImageError::TooLarge);
    }
    let max_width = (max_width as usize).max(1);
    let mut target_w = src_w.min(max_width);
    let mut target_h = ((src_h * target_w + src_w / 2) / src_w).max(1);
    if target_h > MAX_TARGET_HEIGHT {
        target_w = ((target_w * MAX_TARGET_HEIGHT + target_h / 2) / target_h).max(1);
        target_h = MAX_TARGET_HEIGHT;
    }
    if target_w > u16::MAX as usize || target_h > u16::MAX as usize {
        return Err(ImageError::TooLarge);
    }
    Ok((target_w as u16, target_h as u16))
}

/// A resumable image decode. Each [`step`](ImageBuild::step) advances one
/// *bounded* slice — one inflated block for PNG, one MCU row for JPEG — so a
/// multi-megabyte figure never monopolises the caller's loop. Dropping the
/// build abandons the decode; the partial `.fim` fails [`stored_dims`], so a
/// later build simply redoes it.
pub struct ImageBuild {
    reader: ByteReader,
    build: Build,
    /// A DEFLATEd PNG is first streamed here so its ZIP window can be reused
    /// for IDAT's nested zlib stream instead of requiring a second 43 KiB
    /// window at the device heap trough.
    temp_source: Option<String>,
}

// Boxed: the JPEG build carries ~11 KB of Huffman/quant tables by value, and
// boxing keeps the queued builds small handles rather than stack-heavy moves.
enum Build {
    PngSpool(Box<PngSpool>),
    Png(Box<png::PngBuild>),
    Jpeg(Box<jpeg::JpegBuild>),
    Gif(Box<gif::GifBuild>),
}

struct PngSpool {
    path: String,
    written: u64,
    max_width: u32,
    output: String,
    created: bool,
    complete: bool,
}

const MAX_PNG_SOURCE_BYTES: u64 = 8 * 1024 * 1024;

#[inline(never)]
fn begin_jpeg(
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
    max_width: u32,
    path: &str,
    pool: &mut crate::book::inflate::InflatePool,
) -> Result<Box<jpeg::JpegBuild>, ImageError> {
    let value = jpeg::begin(reader, storage, max_width, path)?;
    match pool.take_jpeg_build() {
        Some(mut spare) => {
            *spare = value;
            Ok(spare)
        }
        None => try_boxed(value),
    }
}

#[inline(never)]
fn begin_png(
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
    max_width: u32,
    path: &str,
    pool: &mut crate::book::inflate::InflatePool,
) -> Result<Box<png::PngBuild>, ImageError> {
    try_boxed(png::begin(reader, storage, max_width, path, pool)?)
}

#[inline(never)]
fn begin_gif(
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
    max_width: u32,
    path: &str,
) -> Result<Box<gif::GifBuild>, ImageError> {
    try_boxed(gif::begin(reader, storage, max_width, path)?)
}

impl PngSpool {
    #[inline(never)]
    fn finish(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
        pool: &mut crate::book::inflate::InflatePool,
    ) -> Result<Box<png::PngBuild>, ImageError> {
        let path = core::mem::take(&mut self.path);
        let output = core::mem::take(&mut self.output);
        reader.switch_to_file(path, self.written, pool);
        begin_png(reader, storage, self.max_width, &output, pool)
    }
}

impl ImageBuild {
    /// Open `source`, parse the image headers, and set up the `.fim` at
    /// `path`. Errors exactly as [`store`] would (unknown magic, unsupported
    /// feature, over-wide source…).
    pub fn new(
        source: Source,
        storage: &mut dyn Storage,
        max_width: u32,
        path: &str,
        pool: &mut crate::book::inflate::InflatePool,
    ) -> Result<Self, ImageError> {
        crate::profile_scope!(ImageInit);
        let deflated = matches!(source, Source::Deflated { .. });
        let mut reader = ByteReader::new(source, pool)?;
        let mut temp_source = None;
        // Every failure gives the source window back before surfacing — an
        // abandoned job must not bleed the pool.
        let build = (|reader: &mut ByteReader| {
            Ok(match reader.peek2(storage)? {
                [0xFF, 0xD8] => {
                    // Reuse the warmed spare box's storage. Keep the large
                    // JPEG constructor out of this format-dispatch frame.
                    Build::Jpeg(begin_jpeg(reader, storage, max_width, path, pool)?)
                }
                [0x89, b'P'] if deflated => {
                    let scratch = png::scratch_path(path, "fis")?;
                    let mut source_path = String::new();
                    source_path.try_reserve_exact(scratch.len())?;
                    source_path.push_str(&scratch);
                    let mut output = String::new();
                    output.try_reserve_exact(path.len())?;
                    output.push_str(path);
                    temp_source = Some(scratch);
                    Build::PngSpool(try_boxed(PngSpool {
                        path: source_path,
                        written: 0,
                        max_width,
                        output,
                        created: false,
                        complete: false,
                    })?)
                }
                [0x89, b'P'] => Build::Png(begin_png(reader, storage, max_width, path, pool)?),
                [b'G', b'I'] => Build::Gif(begin_gif(reader, storage, max_width, path)?),
                _ => return Err(ImageError::Unsupported),
            })
        })(&mut reader);
        match build {
            Ok(build) => Ok(Self {
                reader,
                build,
                temp_source,
            }),
            Err(error) => {
                reader.reclaim(pool);
                Err(error)
            }
        }
    }

    /// The stored (scaled) dimensions this build produces.
    #[must_use]
    #[cfg(test)]
    pub fn dims(&self) -> (u16, u16) {
        match &self.build {
            Build::PngSpool(_) => (0, 0),
            Build::Png(build) => build.dims(),
            Build::Jpeg(build) => build.dims(),
            Build::Gif(build) => build.dims(),
        }
    }

    /// Return every pooled window this build holds — the source reader's and,
    /// for PNG, the decoder's own — so the next image (or the next section
    /// open) reuses them instead of re-carving the heap. Call at the job's
    /// end, completed or abandoned.
    pub fn reclaim(self, pool: &mut crate::book::inflate::InflatePool) {
        self.reader.reclaim(pool);
        match self.build {
            Build::PngSpool(_) => {}
            Build::Png(png) => png.reclaim(pool),
            Build::Jpeg(mut jpeg) => {
                // Free the finished image's resident buffers (luma, scaler,
                // flush) but keep the ~4.4 KB box storage for the next job:
                // reset to the empty placeholder, then park it.
                *jpeg = jpeg::JpegBuild::empty();
                pool.give_jpeg_build(jpeg);
            }
            Build::Gif(_) => {}
        }
    }

    /// Advance one bounded slice.
    pub fn step(
        &mut self,
        storage: &mut dyn Storage,
        pool: &mut crate::book::inflate::InflatePool,
    ) -> Result<StepState, ImageError> {
        crate::profile_scope!(ImageStep);
        let Self {
            reader,
            build,
            temp_source,
        } = self;
        let result = (|| match build {
            Build::PngSpool(spool) => {
                if !spool.created {
                    storage.write_file(&spool.path, &[])?;
                    spool.created = true;
                    return Ok(true);
                }
                if !spool.complete {
                    if reader.spool_step(storage, &spool.path, &mut spool.written)? {
                        return Ok(true);
                    }
                    spool.complete = true;
                    return Ok(true);
                }
                *build = Build::Png(spool.finish(reader, storage, pool)?);
                Ok(true)
            }
            Build::Png(build) => build.step(reader, storage),
            Build::Jpeg(build) => build.step(reader, storage),
            Build::Gif(build) => build.step(reader, storage),
        })();
        if result.is_err() || matches!(result, Ok(false)) {
            if let Some(path) = temp_source.take() {
                let _ = storage.remove_file(&path);
            }
        }
        result.map(|more| {
            if more {
                StepState::More
            } else {
                StepState::Done
            }
        })
    }
}

/// The `.fim` path for image `id` in cache directory `dir` — its
/// [bucket](bucket_dir), then 8 hex chars plus the extension, 8.3-clean for
/// the SD card's FAT filesystem.
#[must_use]
pub fn fim_path(dir: &str, id: ImageId) -> String {
    let mut s = bucket_dir(dir, id);
    s.push('/');
    let id = id.raw();
    for shift in (0..8).rev() {
        let nibble = (id >> (shift * 4)) & 0xF;
        // Masked to 0..16, so `from_digit` always succeeds.
        s.push(char::from_digit(nibble, 16).unwrap_or('0'));
    }
    s.push_str(".fim");
    s
}

/// Bounded fallback text stored beside an image's pixels.
pub const MAX_ALT_BYTES: usize = 256;

/// The `.alt` sidecar for image `id`.
#[must_use]
pub fn alt_path(dir: &str, id: ImageId) -> String {
    let mut path = fim_path(dir, id);
    path.truncate(path.len().saturating_sub(3));
    path.push_str("alt");
    path
}

/// Load a valid bounded UTF-8 `alt` sidecar.
pub fn load_alt(dir: &str, id: ImageId, storage: &mut dyn Storage) -> Option<String> {
    let path = alt_path(dir, id);
    let len = usize::try_from(storage.len(&path).ok()?).ok()?;
    if len == 0 || len > MAX_ALT_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).ok()?;
    bytes.resize(len, 0);
    if storage.read_file(&path, &mut bytes).ok()? != len {
        return None;
    }
    let alt = String::from_utf8(bytes).ok()?;
    alt.chars().all(|ch| !ch.is_control()).then_some(alt)
}

/// The bucket directory holding image `id`'s `.fim`: the cache directory split
/// 16 ways by the id's low nibble. On FAT every open scans the whole parent
/// directory, so a chart-heavy book's hundreds of pixel files must not pile
/// into one directory — bucketed, no directory grows past a few dozen entries.
/// The build creates the bucket before queueing the decode.
#[must_use]
pub fn bucket_dir(dir: &str, id: ImageId) -> String {
    let mut s = String::from(dir);
    s.push('/');
    s.push(crate::book::hex_digit(id.raw()));
    s
}

/// Book-wide index of complete `.fim` files. A valid empty index is
/// authoritative: cold builds skip every missing-file probe. Each fixed-size
/// record carries its own checksum, so an interrupted append or corrupt byte
/// resets the derived index and lets the normal decode path rebuild it.
pub(super) struct Manifest {
    path: String,
    entries: Vec<ImageRef>,
    persisted: bool,
}

const MANIFEST_MAGIC: &[u8; 4] = b"FMI\x01";
const MANIFEST_RECORD: usize = 16;
const MANIFEST_MAX_RECORDS: usize = 4096;

/// Largest well-formed manifest file: magic plus the record cap.
const MANIFEST_MAX_BYTES: usize = MANIFEST_MAGIC.len() + MANIFEST_RECORD * MANIFEST_MAX_RECORDS;

impl Manifest {
    pub(super) fn empty(dir: &str) -> Self {
        Self {
            path: manifest_path(dir),
            entries: Vec::new(),
            persisted: false,
        }
    }

    pub(super) fn load(dir: &str, reset: bool, storage: &mut dyn Storage) -> Self {
        let mut manifest = Self::empty(dir);
        if reset {
            manifest.discard(storage);
            return manifest;
        }

        let len = match storage.len(&manifest.path) {
            Ok(len) => match usize::try_from(len) {
                Ok(len) => len,
                Err(_) => return manifest,
            },
            Err(StorageError::NotFound) => return manifest,
            Err(_) => return manifest,
        };
        if len < MANIFEST_MAGIC.len()
            || len > MANIFEST_MAX_BYTES
            || !(len - MANIFEST_MAGIC.len()).is_multiple_of(MANIFEST_RECORD)
        {
            manifest.reset(storage);
            return manifest;
        }
        let records = (len - MANIFEST_MAGIC.len()) / MANIFEST_RECORD;
        if manifest.entries.try_reserve_exact(records).is_err() {
            return manifest;
        }
        let mut magic = [0u8; MANIFEST_MAGIC.len()];
        if storage.read_at(&manifest.path, 0, &mut magic) != Ok(magic.len())
            || &magic != MANIFEST_MAGIC
        {
            manifest.reset(storage);
            return manifest;
        }
        let mut buf = [0u8; MANIFEST_RECORD * 32];
        let mut offset = MANIFEST_MAGIC.len();
        while offset < len {
            let take = (len - offset).min(buf.len());
            let Some(chunk) = buf.get_mut(..take) else {
                manifest.reset(storage);
                return manifest;
            };
            if storage.read_at(&manifest.path, offset as u64, chunk) != Ok(take) {
                manifest.reset(storage);
                return manifest;
            }
            for record in chunk.chunks_exact(MANIFEST_RECORD) {
                let Some(entry) = parse_manifest_record(record) else {
                    manifest.reset(storage);
                    return manifest;
                };
                manifest.entries.push(entry);
            }
            offset += take;
        }
        if manifest.entries.len() != records {
            manifest.reset(storage);
            return manifest;
        }
        manifest.persisted = true;
        manifest
    }

    pub(super) fn get(&self, id: ImageId) -> Option<(u16, u16)> {
        self.entries
            .iter()
            .rev()
            .find_map(|entry| (entry.id == id).then_some((entry.width, entry.height)))
    }

    pub(super) async fn record(
        &mut self,
        id: ImageId,
        width: u16,
        height: u16,
        storage: &mut (impl ferris_hal::AsyncStorage + ?Sized),
    ) {
        if self.len() >= MANIFEST_MAX_RECORDS
            || self.get(id) == Some((width, height))
            || self.entries.try_reserve_exact(1).is_err()
        {
            return;
        }
        let Some(file_len) = stored_len(width, height) else {
            return;
        };
        let mut record = [0u8; MANIFEST_RECORD];
        record[..4].copy_from_slice(&id.to_le_bytes());
        record[4..6].copy_from_slice(&width.to_le_bytes());
        record[6..8].copy_from_slice(&height.to_le_bytes());
        record[8..12].copy_from_slice(&file_len.to_le_bytes());
        let checksum = manifest_checksum(&record[..12]);
        record[12..].copy_from_slice(&checksum.to_le_bytes());

        let written = if self.persisted {
            storage.append_file(&self.path, &record).await
        } else {
            let mut first = [0u8; MANIFEST_MAGIC.len() + MANIFEST_RECORD];
            let (magic, entry) = first.split_at_mut(MANIFEST_MAGIC.len());
            magic.copy_from_slice(MANIFEST_MAGIC);
            entry.copy_from_slice(&record);
            storage.write_file(&self.path, &first).await
        };
        self.persisted = written.is_ok();
        self.entries.push(ImageRef { id, width, height });
    }

    fn reset(&mut self, storage: &mut dyn Storage) {
        self.entries.clear();
        self.persisted = storage.write_file(&self.path, MANIFEST_MAGIC).is_ok();
    }

    fn discard(&mut self, storage: &mut dyn Storage) {
        self.entries.clear();
        let _ = storage.remove_file(&self.path);
        self.persisted = false;
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

fn parse_manifest_record(record: &[u8]) -> Option<ImageRef> {
    let id = ImageId::from_le_bytes(record.get(..4)?.try_into().ok()?);
    let width = u16::from_le_bytes(record.get(4..6)?.try_into().ok()?);
    let height = u16::from_le_bytes(record.get(6..8)?.try_into().ok()?);
    let file_len = u32::from_le_bytes(record.get(8..12)?.try_into().ok()?);
    let checksum = u32::from_le_bytes(record.get(12..)?.try_into().ok()?);
    (stored_len(width, height) == Some(file_len)
        && manifest_checksum(record.get(..12)?) == checksum)
        .then_some(ImageRef { id, width, height })
}

fn manifest_path(dir: &str) -> String {
    let mut path = String::from(dir);
    path.push_str("/images.fmi");
    path
}

fn stored_len(width: u16, height: u16) -> Option<u32> {
    let len = (FIM_HEADER as u64)
        .checked_add((GrayImage::stride(width) as u64).checked_mul(u64::from(height))?)?;
    u32::try_from(len).ok()
}

fn manifest_checksum(bytes: &[u8]) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    for &byte in bytes {
        hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
    }
    hash
}

/// The dimensions of the *complete* `.fim` file at `path`, or `None` if it is
/// missing, malformed, or truncated (its length disagrees with its header —
/// e.g. a decode that failed mid-write). The cache builder's reuse probe: a
/// partial file reads as "not decoded", so the build retries it.
pub fn stored_dims(path: &str, storage: &mut dyn Storage) -> Option<(u16, u16)> {
    let mut header = [0u8; FIM_HEADER];
    // `read_file`, not `read_at`: a one-shot open that leaves the device's
    // sticky read handles (the book archive, the paged section) untouched —
    // this probe runs per image reference and must not evict them.
    let n = storage.read_file(path, &mut header).ok()?;
    let (width, height) = parse_header(header.get(..n)?)?;
    let expected = FIM_HEADER as u64 + (GrayImage::stride(width) as u64) * u64::from(height);
    (storage.len(path).ok()? == expected).then_some((width, height))
}

/// A large image rendered in bands straight from its `.fim` file — the
/// disk-side twin of a resident [`GrayImage`]. Holds only the file's path,
/// its dimensions, and how its tones lower ([`ToneMap`]); the pixels stay on
/// the card and the renderer pulls them one bounded strip of rows at a time
/// ([`read_rows`](Self::read_rows)). This is what lets a full-page cover
/// (~85 KB packed — more contiguous heap than a post-decode fragmented free
/// list ever has) show at full resolution (#57).
#[derive(Clone, PartialEq, Eq)]
pub struct BandImage {
    path: String,
    width: u16,
    height: u16,
    /// Whether drawing needs the grayscale passes, with `tone` already
    /// accounted for — precomputed at [`open`](Self::open) so the render
    /// path's gray decision stays storage-free.
    has_gray: bool,
    tone: ToneMap,
}

impl BandImage {
    /// Scratch ceiling for one band of rows — both the renderer's draw buffer
    /// and the open-time gray scan size themselves under this. Small enough
    /// that the fragmented post-decode heap always has the hole, large enough
    /// that a full-width band still spans dozens of rows (~34 at 480 px).
    pub const BAND_SCRATCH_BYTES: usize = 4096;

    /// Open the *complete* `.fim` for image `id` without loading its pixels:
    /// probe the stored dimensions (a partial or missing file fails, exactly
    /// like [`stored_dims`]), resolve the tone map for those dimensions via
    /// `tone_for`, and — only when the tones keep gray — scan the file in
    /// bounded chunks for any gray pixel, stopping at the first hit (a
    /// dithered image grays within its first rows). A scan that cannot read
    /// or allocate reports gray conservatively: a needless grayscale pass
    /// costs one slow refresh, while the opposite error would render gray
    /// pixels as solid black.
    pub fn open(
        dir: &str,
        id: ImageId,
        storage: &mut dyn Storage,
        tone_for: impl FnOnce(u16, u16) -> ToneMap,
    ) -> Option<Self> {
        let path = fim_path(dir, id);
        let (width, height) = stored_dims(&path, storage)?;
        let tone = tone_for(width, height);
        let has_gray = match tone {
            ToneMap::Keep => scan_has_gray(&path, width, height, storage),
            ToneMap::Collapse | ToneMap::Darken => false,
        };
        Some(Self {
            path,
            width,
            height,
            has_gray,
            tone,
        })
    }

    /// Stored width in pixels.
    #[must_use]
    pub fn width(&self) -> u16 {
        self.width
    }

    /// Stored height in pixels.
    #[must_use]
    pub fn height(&self) -> u16 {
        self.height
    }

    /// Whether drawing this image needs the grayscale passes (tone map
    /// already applied).
    #[must_use]
    pub fn has_gray(&self) -> bool {
        self.has_gray
    }

    /// Read the packed rows starting at row `y` into `buf` (whose length must
    /// be a whole number of rows) and apply the tone map, so callers see
    /// exactly the pixels a resident load would hold. `false` when storage
    /// could not produce every requested byte — the caller abandons the draw
    /// and a later present retries.
    pub fn read_rows(&self, y: u16, buf: &mut [u8], storage: &mut dyn Storage) -> bool {
        let stride = GrayImage::stride(self.width);
        debug_assert!(buf.len().is_multiple_of(stride.max(1)));
        let offset = FIM_HEADER as u64 + u64::from(y) * stride as u64;
        match storage.read_at(&self.path, offset, buf) {
            Ok(n) if n == buf.len() => {
                self.tone.apply(buf);
                true
            }
            _ => false,
        }
    }
}

/// The debug scene dump prints elements via `Debug`; keep the same compact
/// shape as [`GrayImage`]'s, plus the banded marker.
impl core::fmt::Debug for BandImage {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "BandImage({}x{}{})",
            self.width,
            self.height,
            if self.has_gray { " gray" } else { "" }
        )
    }
}

/// Whether the `.fim` at `path` holds any gray pixel, scanning in bounded
/// chunks with an early exit on the first hit. Read or allocation failures
/// report `true` (see [`BandImage::open`] for why conservative-gray is the
/// safe direction).
fn scan_has_gray(path: &str, width: u16, height: u16, storage: &mut dyn Storage) -> bool {
    let total = GrayImage::stride(width) * height as usize;
    let chunk = BandImage::BAND_SCRATCH_BYTES.min(total).max(1);
    let mut buf = Vec::new();
    if buf.try_reserve_exact(chunk).is_err() {
        return true;
    }
    buf.resize(chunk, 0);
    let mut offset = FIM_HEADER as u64;
    let mut remaining = total;
    while remaining > 0 {
        let want = chunk.min(remaining);
        let Some(dst) = buf.get_mut(..want) else {
            return true;
        };
        let Ok(n) = storage.read_at(path, offset, dst) else {
            return true;
        };
        if n == 0 {
            return true;
        }
        if dst.get(..n).is_some_and(|read| {
            read.iter()
                .copied()
                .any(crate::render::packed_byte_has_gray)
        }) {
            return true;
        }
        offset += n as u64;
        remaining -= n;
    }
    false
}

/// Load a `.fim` file as a [`GrayImage`], or `None` when it is missing,
/// malformed, or its pixel payload exceeds `budget` bytes (the caller's
/// remaining page-image allowance).
pub fn load(dir: &str, id: ImageId, budget: usize, storage: &mut dyn Storage) -> Option<GrayImage> {
    crate::profile_scope!(ImageLoad);
    let path = fim_path(dir, id);
    let len = storage.len(&path).ok()?;
    let payload = (len as usize).checked_sub(FIM_HEADER)?;
    if payload > budget {
        return None;
    }
    crate::book::inflate::mark(9);
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len as usize).ok()?;
    bytes.resize(len as usize, 0);
    let n = storage.read_file(&path, &mut bytes).ok()?;
    if n != bytes.len() {
        return None;
    }
    let (width, height) = parse_header(&bytes)?;
    bytes.drain(..FIM_HEADER);
    GrayImage::new(width, height, bytes)
}

/// Widest source image any decoder accepts. Bounds the per-row scratch (a JPEG
/// MCU-row of luma at width 2048 is 32 KB; a PNG raw row at most 16 KB) so a
/// huge image can never exhaust the device heap mid-decode.
pub const MAX_SRC_WIDTH: usize = 2048;

/// Tallest *output* an image scales to. A pathologically tall strip is scaled
/// down further (aspect kept) rather than allowed to write an absurd file.
const MAX_TARGET_HEIGHT: usize = 1600;

/// `.fim` header: magic `b'F'`, version, width u16 LE, height u16 LE.
const FIM_HEADER: usize = 6;
const FIM_MAGIC: u8 = b'F';
const FIM_VERSION: u8 = 1;

fn parse_header(bytes: &[u8]) -> Option<(u16, u16)> {
    match bytes.get(..FIM_HEADER)? {
        &[FIM_MAGIC, FIM_VERSION, w0, w1, h0, h1] => {
            Some((u16::from_le_bytes([w0, w1]), u16::from_le_bytes([h0, h1])))
        }
        _ => None,
    }
}

/// A buffered pull-reader over a [`Source`]: the decoders consume bytes
/// sequentially through this, whichever side of storage the bytes live on and
/// whether or not the ZIP compressed them.
pub struct ByteReader {
    source: Source,
    buf: Vec<u8>,
    have: usize,
    pos: usize,
    /// Streaming inflater for a [`Source::Deflated`] entry, plus its bounded
    /// compressed-input window. Allocated on first use.
    inflate: Option<Box<InflateState>>,
    comp_buf: Vec<u8>,
    comp_have: usize,
    comp_pos: usize,
    inflate_done: bool,
}

/// Granularity of input pulls. Large enough that a storage transaction (an SD
/// read) amortises over many decoded bytes — at 512 B a multi-megabyte chart
/// cost thousands of card round-trips.
const PULL_CHUNK: usize = 4096;

impl ByteReader {
    fn new(
        source: Source,
        pool: &mut crate::book::inflate::InflatePool,
    ) -> Result<Self, ImageError> {
        crate::book::inflate::mark(3);
        let mut buf = Vec::new();
        buf.try_reserve_exact(PULL_CHUNK)?;
        buf.resize(PULL_CHUNK, 0);
        // A DEFLATEd entry borrows its window (and input buffer) up front:
        // pulls never allocate, so a decode can't die mid-image on a
        // fragmented heap.
        let (inflate, comp_buf) = match &source {
            Source::Deflated { .. } => {
                let state = pool.take(DataFormat::Raw).ok_or(ImageError::OutOfMemory)?;
                let mut comp = Vec::new();
                if comp.try_reserve_exact(PULL_CHUNK).is_err() {
                    pool.give(state);
                    return Err(ImageError::OutOfMemory);
                }
                comp.resize(PULL_CHUNK, 0);
                (Some(state), comp)
            }
            Source::File { .. } => (None, Vec::new()),
        };
        Ok(Self {
            source,
            buf,
            have: 0,
            pos: 0,
            inflate,
            comp_buf,
            comp_have: 0,
            comp_pos: 0,
            inflate_done: false,
        })
    }

    /// Hand the DEFLATE window (if this source had one) back to the pool.
    fn reclaim(self, pool: &mut crate::book::inflate::InflatePool) {
        if let Some(state) = self.inflate {
            pool.give(state);
        }
    }

    /// Spill one decompressed source chunk. Used only for a PNG nested inside
    /// a DEFLATEd ZIP entry so the same inflater window can serve both layers.
    fn spool_step(
        &mut self,
        storage: &mut dyn Storage,
        path: &str,
        written: &mut u64,
    ) -> Result<bool, ImageError> {
        // Refill and append are separate slices: both descend through the
        // device's deep SD stack, and keeping the outer inflater's frame alive
        // under the following write crosses the X3 stack guard.
        if self.pos == self.have {
            return self.refill(storage);
        }
        let chunk = self
            .buf
            .get(self.pos..self.have)
            .ok_or(ImageError::Corrupt)?;
        let next = written
            .checked_add(chunk.len() as u64)
            .ok_or(ImageError::TooLarge)?;
        if next > MAX_PNG_SOURCE_BYTES {
            return Err(ImageError::TooLarge);
        }
        storage.append_file(path, chunk)?;
        self.pos = self.have;
        *written = next;
        Ok(true)
    }

    /// Retire the outer ZIP inflater and point this reader at its completed
    /// spill. The pool immediately hands that same warm window to PNG's zlib
    /// decoder.
    fn switch_to_file(
        &mut self,
        path: String,
        len: u64,
        pool: &mut crate::book::inflate::InflatePool,
    ) {
        if let Some(state) = self.inflate.take() {
            pool.give(state);
        }
        self.source = Source::File {
            path,
            offset: 0,
            len,
        };
        self.have = 0;
        self.pos = 0;
        self.comp_buf = Vec::new();
        self.comp_have = 0;
        self.comp_pos = 0;
        self.inflate_done = false;
    }

    /// The next two bytes without consuming them (format dispatch).
    fn peek2(&mut self, storage: &mut dyn Storage) -> Result<[u8; 2], ImageError> {
        while self.have - self.pos < 2 {
            if !self.refill(storage)? {
                return Err(ImageError::Corrupt);
            }
        }
        let a = self.buf.get(self.pos).copied().unwrap_or(0);
        let b = self.buf.get(self.pos + 1).copied().unwrap_or(0);
        Ok([a, b])
    }

    /// The next byte, or `Corrupt` at end of input.
    pub fn byte(&mut self, storage: &mut dyn Storage) -> Result<u8, ImageError> {
        if self.pos == self.have && !self.refill(storage)? {
            return Err(ImageError::Corrupt);
        }
        let b = self.buf.get(self.pos).copied().ok_or(ImageError::Corrupt)?;
        self.pos += 1;
        Ok(b)
    }

    /// A big-endian u16 (JPEG/PNG lengths are big-endian).
    pub fn be16(&mut self, storage: &mut dyn Storage) -> Result<u16, ImageError> {
        Ok(u16::from_be_bytes([
            self.byte(storage)?,
            self.byte(storage)?,
        ]))
    }

    /// A big-endian u32.
    pub fn be32(&mut self, storage: &mut dyn Storage) -> Result<u32, ImageError> {
        Ok(u32::from_be_bytes([
            self.byte(storage)?,
            self.byte(storage)?,
            self.byte(storage)?,
            self.byte(storage)?,
        ]))
    }

    /// Fill `out` completely, or `Corrupt`. Bulk-copies from the pull buffer
    /// (the PNG inflater reads whole chunks through this).
    pub fn exact(&mut self, storage: &mut dyn Storage, out: &mut [u8]) -> Result<(), ImageError> {
        let mut filled = 0;
        while filled < out.len() {
            if self.pos == self.have && !self.refill(storage)? {
                return Err(ImageError::Corrupt);
            }
            let take = (out.len() - filled).min(self.have - self.pos);
            let src = self
                .buf
                .get(self.pos..self.pos + take)
                .ok_or(ImageError::Corrupt)?;
            let dst = out
                .get_mut(filled..filled + take)
                .ok_or(ImageError::Corrupt)?;
            dst.copy_from_slice(src);
            self.pos += take;
            filled += take;
        }
        Ok(())
    }

    /// Discard `n` bytes (segment skipping).
    pub fn skip(&mut self, storage: &mut dyn Storage, mut n: u64) -> Result<(), ImageError> {
        while n > 0 {
            let buffered = (self.have - self.pos) as u64;
            if buffered > 0 {
                let take = buffered.min(n);
                self.pos += take as usize;
                n -= take;
                continue;
            }
            if !self.refill(storage)? {
                return Err(ImageError::Corrupt);
            }
        }
        Ok(())
    }

    /// Pull the next chunk from the source. `Ok(false)` at end of input.
    fn refill(&mut self, storage: &mut dyn Storage) -> Result<bool, ImageError> {
        self.pos = 0;
        self.have = 0;
        match &mut self.source {
            Source::File { path, offset, len } => {
                if *len == 0 {
                    return Ok(false);
                }
                let want = (*len).min(self.buf.len() as u64) as usize;
                let Some(dst) = self.buf.get_mut(..want) else {
                    return Err(ImageError::Corrupt);
                };
                let n = storage.read_at(path, *offset, dst)?;
                if n == 0 {
                    return Ok(false);
                }
                *offset += n as u64;
                *len -= n as u64;
                self.have = n;
                Ok(true)
            }
            Source::Deflated { .. } => self.refill_inflated(storage),
        }
    }

    /// Refill by inflating the DEFLATEd entry's next window (raw DEFLATE — a
    /// ZIP entry has no zlib wrapper).
    fn refill_inflated(&mut self, storage: &mut dyn Storage) -> Result<bool, ImageError> {
        if self.inflate_done || self.inflate.is_none() {
            return Ok(false);
        }
        loop {
            // Refill the compressed window when spent.
            if self.comp_pos == self.comp_have {
                let Source::Deflated { path, offset, len } = &mut self.source else {
                    return Err(ImageError::Corrupt);
                };
                if *len > 0 {
                    let want = (*len).min(self.comp_buf.len() as u64) as usize;
                    let dst = self.comp_buf.get_mut(..want).ok_or(ImageError::Corrupt)?;
                    let n = storage.read_at(path, *offset, dst)?;
                    if n == 0 {
                        return Err(ImageError::Corrupt); // truncated entry
                    }
                    *offset += n as u64;
                    *len -= n as u64;
                    self.comp_have = n;
                    self.comp_pos = 0;
                }
            }
            let Some(state) = self.inflate.as_mut() else {
                return Ok(false);
            };
            let input = self
                .comp_buf
                .get(self.comp_pos..self.comp_have)
                .ok_or(ImageError::Corrupt)?;
            let result = inflate(state, input, &mut self.buf, MZFlush::None);
            self.comp_pos += result.bytes_consumed;
            match result.status {
                Ok(MZStatus::StreamEnd) => {
                    // The window stays held for the pool: `reclaim` returns
                    // it at the job's end, ready for the next decode.
                    self.inflate_done = true;
                }
                Ok(_) | Err(MZError::Buf) => {}
                Err(_) => return Err(ImageError::Corrupt),
            }
            if result.bytes_written > 0 {
                self.have = result.bytes_written;
                return Ok(true);
            }
            if self.inflate_done {
                return Ok(false);
            }
            // No output yet. Only two no-output cases may loop: input was
            // consumed (progress), or the compressed window is spent and more
            // can be read. Anything else — including zero progress with input
            // still in hand — is a broken stream; retrying would spin forever.
            if result.bytes_consumed == 0 {
                if self.comp_pos < self.comp_have {
                    return Err(ImageError::Corrupt);
                }
                let Source::Deflated { len, .. } = &self.source else {
                    return Err(ImageError::Corrupt);
                };
                if *len == 0 {
                    return Err(ImageError::Corrupt);
                }
            }
        }
    }
}

/// The shared back half of both decoders: accept full-resolution luminance rows
/// top to bottom, box-average them down to the target size, ordered-dither each
/// completed target row to 4 levels, pack it 2bpp, and stream it to the `.fim`
/// file in [`FIM_FLUSH`]-sized batches.
pub(crate) struct GrayWriter {
    path: String,
    /// The file has been created (header written); later flushes append.
    created: bool,
    src_w: usize,
    src_h: usize,
    target_w: usize,
    target_h: usize,
    /// Per-target-column luminance sum for the source rows of the current
    /// vertical bucket.
    acc: Vec<u32>,
    /// Per-target-column count of contributing source pixels *per source row*
    /// (fixed by the horizontal mapping).
    col_count: Vec<u32>,
    /// Source rows accumulated into the current bucket.
    rows_in_bucket: u32,
    /// Source rows consumed so far.
    src_y: usize,
    /// Target rows emitted so far.
    target_y: usize,
    /// Packed rows awaiting the next flush (header included in the first).
    out: Vec<u8>,
}

/// Packed bytes buffered before appending to the `.fim` file — batches SD
/// writes without ever holding the whole image. Each append is one FAT
/// path-open (~250-330 ms), so bigger batches are faster — but this buffer
/// lives *inside* the image job, the decode's tightest moment (JPEG tables,
/// row scratch, and the scaler all stacked on the warmed pool), and even
/// 10 KB here deterministically OOM'd the first chart of a cold open on
/// device. 8 KB is the level the image phase sustains; the text-side batch
/// ([`FLUSH_BYTES`](crate::book)) keeps its larger size — its phase has the
/// headroom.
const FIM_FLUSH: usize = 8192;

impl GrayWriter {
    /// A writer scaling `src_w` × `src_h` down to fit `max_width` (never up),
    /// with the output height capped at [`MAX_TARGET_HEIGHT`] (aspect kept),
    /// streaming into the file at `path`.
    pub(crate) fn new(
        src_w: usize,
        src_h: usize,
        max_width: u32,
        path: &str,
    ) -> Result<Self, ImageError> {
        let (target_w, target_h) = scaled_dims(src_w, src_h, max_width)?;
        let (target_w, target_h) = (target_w as usize, target_h as usize);
        crate::book::inflate::mark(5);
        let mut path_owned = String::new();
        path_owned.try_reserve_exact(path.len())?;
        path_owned.push_str(path);
        let alloc_u32 = |len: usize| -> Result<Vec<u32>, ImageError> {
            let mut v = Vec::new();
            v.try_reserve_exact(len)?;
            v.resize(len, 0);
            Ok(v)
        };
        let acc = alloc_u32(target_w)?;
        let mut col_count = alloc_u32(target_w)?;
        for x in 0..src_w {
            let tx = x * target_w / src_w;
            if let Some(slot) = col_count.get_mut(tx) {
                *slot += 1;
            }
        }
        let stride = GrayImage::stride(target_w as u16);
        let mut out = Vec::new();
        out.try_reserve_exact(FIM_FLUSH + stride + FIM_HEADER)?;
        out.extend_from_slice(&[
            FIM_MAGIC,
            FIM_VERSION,
            (target_w as u16).to_le_bytes()[0],
            (target_w as u16).to_le_bytes()[1],
            (target_h as u16).to_le_bytes()[0],
            (target_h as u16).to_le_bytes()[1],
        ]);
        Ok(Self {
            path: path_owned,
            created: false,
            src_w,
            src_h,
            target_w,
            target_h,
            acc,
            col_count,
            rows_in_bucket: 0,
            src_y: 0,
            target_y: 0,
            out,
        })
    }

    /// Accept the next source row of 8-bit luminance (`row.len() == src_w`).
    /// Rows past `src_h` are ignored (a JPEG's MCU padding).
    pub(crate) fn push_row(
        &mut self,
        row: &[u8],
        storage: &mut dyn Storage,
    ) -> Result<(), ImageError> {
        if self.src_y >= self.src_h {
            return Ok(());
        }
        if row.len() < self.src_w {
            return Err(ImageError::Corrupt);
        }
        let mut src_x = 0;
        for (slot, count) in self.acc.iter_mut().zip(&self.col_count) {
            let end = src_x + *count as usize;
            let span = row.get(src_x..end).ok_or(ImageError::Corrupt)?;
            *slot += span.iter().map(|&luma| u32::from(luma)).sum::<u32>();
            src_x = end;
        }
        self.rows_in_bucket += 1;
        self.src_y += 1;
        // Flush when the next source row maps to a new target row (or at the
        // last source row).
        let next_ty = if self.src_y >= self.src_h {
            self.target_h
        } else {
            self.src_y * self.target_h / self.src_h
        };
        while self.target_y < next_ty.min(self.target_h) {
            self.flush_row();
        }
        // Keep the final row buffered until `finish`: an exact-length `.fim`
        // is the completion signal, so format-specific scratch can be removed
        // first without a reader racing in and cancelling that cleanup.
        if self.out.len() >= FIM_FLUSH && !self.complete() {
            self.flush_file(storage)?;
        }
        Ok(())
    }

    /// Whether every target row has been emitted.
    pub(crate) fn complete(&self) -> bool {
        self.target_y >= self.target_h
    }

    /// The stored (scaled) dimensions this writer produces.
    #[cfg(test)]
    pub(crate) fn dims(&self) -> (u16, u16) {
        (self.target_w as u16, self.target_h as u16)
    }

    /// Flush the tail. `Corrupt` when the decoder supplied fewer rows than the
    /// header promised.
    pub(crate) fn finish(&mut self, storage: &mut dyn Storage) -> Result<(), ImageError> {
        if !self.complete() {
            return Err(ImageError::Corrupt);
        }
        self.flush_file(storage)
    }

    /// Write the buffered bytes out: the first flush creates/truncates the
    /// file (replacing any partial from an earlier failed decode), the rest
    /// append.
    fn flush_file(&mut self, storage: &mut dyn Storage) -> Result<(), ImageError> {
        if self.out.is_empty() {
            return Ok(());
        }
        let result = if self.created {
            storage.append_file(&self.path, &self.out)
        } else {
            storage.write_file(&self.path, &self.out)
        };
        result?;
        self.created = true;
        self.out.clear();
        Ok(())
    }

    /// Average the current bucket into one target row, dither, pack, append.
    fn flush_row(&mut self) {
        // The Bayer row is fixed for this whole target row; look it up once
        // instead of per pixel.
        let bayer_row = bayer_row(self.target_y);
        let rows = self.rows_in_bucket.max(1);
        let mut packed = 0u8;
        for tx in 0..self.target_w {
            let count = self.col_count.get(tx).copied().unwrap_or(1).max(1) * rows;
            let sum = self.acc.get(tx).copied().unwrap_or(0);
            let luma = (sum / count).min(255) as u8;
            let level = dither_level_in_row(luma, tx, bayer_row);
            packed = (packed << 2) | level;
            if tx % 4 == 3 {
                self.out.push(packed);
                packed = 0;
            }
        }
        // A trailing partial byte packs its pixels into the high bits, matching
        // `GrayImage::level`'s MSB-first unpack.
        if !self.target_w.is_multiple_of(4) {
            packed <<= 2 * (4 - self.target_w % 4);
            self.out.push(packed);
        }
        self.acc.iter_mut().for_each(|slot| *slot = 0);
        self.rows_in_bucket = 0;
        self.target_y += 1;
    }
}

/// 4×4 ordered-dither (Bayer) threshold matrix.
const BAYER: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];

/// Quantise 8-bit luminance to a 2-bit level (0 black … 3 white) with ordered
/// dithering: `floor(luma × 3⁄255 + bayer⁄16)` in integer form, so a flat
/// mid-tone becomes the spatial mix of the two adjacent levels whose average
/// is that tone.
#[cfg(test)]
fn dither_level(luma: u8, x: usize, y: usize) -> u8 {
    dither_level_in_row(luma, x, bayer_row(y))
}

/// The threshold row for output row `y` — hoisted out of the per-pixel loop by
/// [`ImageWriter::flush_row`], which processes a whole row at one `y`.
fn bayer_row(y: usize) -> &'static [u8; 4] {
    BAYER.get(y % 4).unwrap_or(&BAYER[0])
}

/// [`dither_level`] with the Bayer row already resolved.
fn dither_level_in_row(luma: u8, x: usize, row: &[u8; 4]) -> u8 {
    let t = row.get(x % 4).copied().unwrap_or(0) as u32;
    ((u32::from(luma) * 48 + t * 255) / 4080).min(3) as u8
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::ToString;
    use std::time::Instant;
    use std::vec::Vec;

    use super::*;
    use crate::test_support::MemStorage;

    const fn image_id(raw: u32) -> ImageId {
        ImageId::from_raw(raw)
    }

    #[test]
    fn standard_errors_convert_to_the_coarse_image_categories() {
        for error in [
            StorageError::NotAvailable,
            StorageError::NotFound,
            StorageError::Io,
        ] {
            assert_eq!(ImageError::from(error), ImageError::Storage);
        }

        let reserve_error = Vec::<u8>::new()
            .try_reserve(usize::MAX)
            .expect_err("impossible capacity");
        assert_eq!(ImageError::from(reserve_error), ImageError::OutOfMemory);
    }

    /// Run a flat-`luma` image through the writer into storage; return the
    /// `.fim` bytes.
    fn writer_output(src_w: usize, src_h: usize, max_w: u32, luma: u8) -> Vec<u8> {
        let mut storage = MemStorage::default();
        let mut writer = GrayWriter::new(src_w, src_h, max_w, "/t.fim").expect("writer");
        let row = std::vec![luma; src_w];
        for _ in 0..src_h {
            writer.push_row(&row, &mut storage).expect("push");
        }
        writer.finish(&mut storage).expect("finish");
        storage.files.get("/t.fim").expect("written").clone()
    }

    fn writer_row_output(row: &[u8], max_w: u32) -> Vec<u8> {
        let mut storage = MemStorage::default();
        let mut writer = GrayWriter::new(row.len(), 1, max_w, "/t.fim").expect("writer");
        writer.push_row(row, &mut storage).expect("push");
        writer.finish(&mut storage).expect("finish");
        storage.files.get("/t.fim").expect("written").clone()
    }

    impl GrayWriter {
        /// The old hot path, retained only as the release microbenchmark's
        /// same-process reference.
        fn push_row_per_pixel_reference(
            &mut self,
            row: &[u8],
            storage: &mut dyn Storage,
        ) -> Result<(), ImageError> {
            if self.src_y >= self.src_h {
                return Ok(());
            }
            if row.len() < self.src_w {
                return Err(ImageError::Corrupt);
            }
            for (x, &luma) in row.iter().take(self.src_w).enumerate() {
                let tx = x * self.target_w / self.src_w;
                if let Some(slot) = self.acc.get_mut(tx) {
                    *slot += u32::from(luma);
                }
            }
            self.rows_in_bucket += 1;
            self.src_y += 1;
            let next_ty = if self.src_y >= self.src_h {
                self.target_h
            } else {
                self.src_y * self.target_h / self.src_h
            };
            while self.target_y < next_ty.min(self.target_h) {
                self.flush_row();
            }
            if self.out.len() >= FIM_FLUSH && !self.complete() {
                self.flush_file(storage)?;
            }
            Ok(())
        }
    }

    fn time_horizontal_scaler(reference: bool) -> (u128, Vec<u8>) {
        const SRC_W: usize = 1_200;
        const SRC_H: usize = 160;
        const TARGET_W: u32 = 480;

        let row: Vec<u8> = (0..SRC_W)
            .map(|x| ((x * 67 + x / 7) & 0xff) as u8)
            .collect();
        let row = std::hint::black_box(row);
        let mut storage = MemStorage::default();
        let mut writer = GrayWriter::new(
            std::hint::black_box(SRC_W),
            std::hint::black_box(SRC_H),
            std::hint::black_box(TARGET_W),
            "/t.fim",
        )
        .expect("writer");

        let start = Instant::now();
        if reference {
            for _ in 0..SRC_H {
                writer
                    .push_row_per_pixel_reference(std::hint::black_box(&row), &mut storage)
                    .expect("reference row");
            }
        } else {
            for _ in 0..SRC_H {
                writer
                    .push_row(std::hint::black_box(&row), &mut storage)
                    .expect("optimized row");
            }
        }
        let elapsed = start.elapsed().as_nanos();
        writer.finish(&mut storage).expect("finish");
        (
            std::hint::black_box(elapsed),
            storage.files.get("/t.fim").expect("written").clone(),
        )
    }

    #[test]
    fn manifest_round_trips_and_corruption_resets_to_empty() {
        let mut storage = MemStorage::default();
        let mut manifest = Manifest::load("/cache", false, &mut storage);
        assert_eq!(manifest.len(), 0);
        crate::book::drive(manifest.record(image_id(7), 4, 2, &mut storage));
        assert_eq!(
            Manifest::load("/cache", false, &mut storage).get(image_id(7)),
            Some((4, 2))
        );

        storage.files.get_mut(&manifest_path("/cache")).unwrap()[4] ^= 1;
        let repaired = Manifest::load("/cache", false, &mut storage);
        assert_eq!(repaired.len(), 0);
        assert_eq!(
            storage.files.get(&manifest_path("/cache")).unwrap(),
            MANIFEST_MAGIC
        );
    }

    #[test]
    fn manifest_rejects_an_interrupted_append() {
        let mut storage = MemStorage::default();
        let mut manifest = Manifest::load("/cache", false, &mut storage);
        crate::book::drive(manifest.record(image_id(7), 4, 2, &mut storage));
        storage
            .append_file(&manifest_path("/cache"), b"torn")
            .unwrap();

        assert_eq!(Manifest::load("/cache", false, &mut storage).len(), 0);
    }

    /// A JPEG fixture from the shared corpus.
    fn jpeg_fixture(name: &str) -> Vec<u8> {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/images")
            .join(name);
        std::fs::read(&path).unwrap_or_else(|e| panic!("read {name}: {e}"))
    }

    #[test]
    fn the_jpeg_build_box_is_pooled_and_reused_across_jobs() {
        // A fresh pool holds no spare. Run two JPEG jobs: the first allocates
        // its build box and parks it on reclaim; the second must reuse that
        // *same* allocation — the #53 per-image trough box this reuse removes.
        let mut pool = crate::book::inflate::InflatePool::new();
        assert!(
            pool.take_jpeg_build().is_none(),
            "a fresh pool has no spare box"
        );

        let bytes = jpeg_fixture("flat-white-64x48.jpg");
        let mut storage = MemStorage::default();

        // Run one JPEG job and return the address of the box parked afterwards.
        let mut run_job = || {
            storage.seed("/src.jpg", &bytes);
            let source = Source::File {
                path: "/src.jpg".to_string(),
                offset: 0,
                len: bytes.len() as u64,
            };
            let mut build = ImageBuild::new(source, &mut storage, 480, "/out.fim", &mut pool)
                .expect("jpeg build");
            while build.step(&mut storage, &mut pool).expect("step") == StepState::More {}
            build.reclaim(&mut pool);
            let parked = pool.take_jpeg_build().expect("box parked after reclaim");
            let addr = core::ptr::addr_of!(*parked) as usize;
            pool.give_jpeg_build(parked);
            addr
        };

        let first = run_job();
        assert_eq!(
            run_job(),
            first,
            "the second job reused the first job's box"
        );
    }

    #[test]
    fn warming_pre_seeds_the_box_so_the_first_job_allocates_none() {
        // The lazy-fill regression: without warming, the *first* JPEG job must
        // allocate its box, and if the heap refuses it (fragmented from the
        // start — a cover-image book's deep restore), the pool never seeds and
        // every later JPEG fails too, so the book shows no pictures. Warming
        // carves the box at session open while the heap is whole, so the first
        // job already finds a spare and allocates nothing for it.
        let mut pool = crate::book::inflate::InflatePool::new();
        assert!(pool.take_jpeg_build().is_none(), "fresh pool: no spare");

        warm_jpeg_build(&mut pool);
        let spare = pool.take_jpeg_build().expect("warm parks a spare box");
        let warmed = core::ptr::addr_of!(*spare) as usize;
        pool.give_jpeg_build(spare);

        // The first job reuses the *warmed* box (same allocation), not a fresh
        // one — so a heap that can't hand out a 4.4 KB box mid-decode never
        // blocks the decode.
        let bytes = jpeg_fixture("flat-white-64x48.jpg");
        let mut storage = MemStorage::default();
        storage.seed("/src.jpg", &bytes);
        let source = Source::File {
            path: "/src.jpg".to_string(),
            offset: 0,
            len: bytes.len() as u64,
        };
        let mut build =
            ImageBuild::new(source, &mut storage, 480, "/out.fim", &mut pool).expect("jpeg build");
        while build.step(&mut storage, &mut pool).expect("step") == StepState::More {}
        build.reclaim(&mut pool);

        let parked = pool.take_jpeg_build().expect("box parked after the job");
        assert_eq!(
            core::ptr::addr_of!(*parked) as usize,
            warmed,
            "the first job reused the warmed box"
        );
    }

    #[test]
    fn jpeg_build_box_allocation_failure_is_recoverable() {
        let (build, refused) = crate::book::epub::tests::with_refused_layout(
            core::alloc::Layout::new::<jpeg::JpegBuild>(),
            || try_boxed(jpeg::JpegBuild::empty()),
        );

        assert!(refused, "test allocator did not see the JPEG build layout");
        assert!(matches!(build, Err(ImageError::OutOfMemory)));
    }

    #[test]
    fn gray_writer_path_allocation_failure_is_recoverable() {
        let path = "/out.fim";
        let layout = core::alloc::Layout::array::<u8>(path.len()).expect("path layout");
        let (writer, refused) = crate::book::epub::tests::with_refused_layout(layout, || {
            GrayWriter::new(8, 8, 8, path)
        });

        assert!(refused, "test allocator did not see the writer path layout");
        assert!(matches!(writer, Err(ImageError::OutOfMemory)));
    }

    #[test]
    fn dither_maps_black_and_white_exactly() {
        for x in 0..4 {
            for y in 0..4 {
                assert_eq!(dither_level(0, x, y), 0, "black stays black");
                assert_eq!(dither_level(255, x, y), 3, "white stays white");
            }
        }
    }

    #[test]
    fn dither_mid_gray_mixes_adjacent_levels_averaging_to_the_tone() {
        // Over one full 4x4 tile, a flat mid-tone must dither to a mix whose
        // mean is within half a level of luma*3/255.
        for luma in [64u8, 128, 192] {
            let mut sum = 0u32;
            for y in 0..4 {
                for x in 0..4 {
                    let level = dither_level(luma, x, y);
                    assert!(level <= 3);
                    sum += u32::from(level);
                }
            }
            let mean_x16 = sum; // 16 samples
            let want_x16 = u32::from(luma) * 48 / 255;
            let diff = mean_x16.abs_diff(want_x16);
            assert!(
                diff <= 8,
                "luma {luma}: mean {mean_x16}/16 vs {want_x16}/16"
            );
        }
    }

    #[test]
    fn dither_is_monotone_in_luminance() {
        for y in 0..4 {
            for x in 0..4 {
                let mut prev = 0;
                for luma in 0..=255u8 {
                    let level = dither_level(luma, x, y);
                    assert!(level >= prev, "level dropped at luma {luma} ({x},{y})");
                    prev = level;
                }
            }
        }
    }

    #[test]
    fn writer_emits_header_and_exact_row_bytes() {
        let fim = writer_output(6, 3, 100, 255);
        // Header + 3 rows of ceil(6/4)=2 bytes.
        assert_eq!(fim.len(), FIM_HEADER + 3 * 2);
        assert_eq!(parse_header(&fim), Some((6, 3)));
        // All white: every pixel level 3; the 2 trailing pad pixels are zeroed.
        let image = GrayImage::new(6, 3, fim[FIM_HEADER..].to_vec()).expect("image");
        for y in 0..3 {
            for x in 0..6 {
                assert_eq!(image.level(x, y), 3);
            }
        }
    }

    #[test]
    fn writer_scales_down_but_never_up() {
        assert_eq!(
            parse_header(&writer_output(200, 100, 50, 128)),
            Some((50, 25))
        );
        assert_eq!(
            parse_header(&writer_output(30, 40, 100, 128)),
            Some((30, 40)),
            "never upscale"
        );
    }

    #[test]
    fn writer_horizontal_buckets_preserve_exact_pixels() {
        assert_eq!(
            writer_row_output(&[0, 255, 0, 255], 4),
            [b'F', 1, 4, 0, 1, 0, 0x33],
            "no scaling"
        );
        assert_eq!(
            writer_row_output(&[0, 0, 0, 255, 255, 0, 0], 3),
            [b'F', 1, 3, 0, 1, 0, 0x30],
            "uneven 7-to-3 buckets and packed-byte padding"
        );
        assert_eq!(
            writer_row_output(&[0, 0, 0, 0, 255, 255, 255, 255], 1),
            [b'F', 1, 1, 0, 1, 0, 0x40],
            "all source pixels contribute to a width-one target"
        );
        assert_eq!(
            writer_row_output(&[0, 0, 0, 0, 0, 0, 0, 0, 255, 255], 4),
            [b'F', 1, 4, 0, 1, 0, 0x03],
            "the final short source bucket is not dropped"
        );
    }

    #[test]
    #[ignore = "host timing probe; run with --release --ignored --nocapture"]
    fn writer_horizontal_bucket_microbench() {
        let mut optimized = Vec::new();
        let mut reference = Vec::new();
        for sample in 0..25 {
            let ((optimized_ns, optimized_fim), (reference_ns, reference_fim)) = if sample % 2 == 0
            {
                (time_horizontal_scaler(false), time_horizontal_scaler(true))
            } else {
                let reference = time_horizontal_scaler(true);
                let optimized = time_horizontal_scaler(false);
                (optimized, reference)
            };
            assert_eq!(optimized_fim, reference_fim);
            optimized.push(optimized_ns);
            reference.push(reference_ns);
        }
        optimized.sort_unstable();
        reference.sort_unstable();
        let summary = |samples: &[u128]| {
            (
                samples[0],
                samples[samples.len() / 2],
                samples[samples.len() - 1],
            )
        };
        let (optimized_min, optimized_median, optimized_max) = summary(&optimized);
        let (reference_min, reference_median, reference_max) = summary(&reference);
        std::eprintln!(
            "horizontal scaler ns (25 samples): optimized min/median/max \
             {optimized_min}/{optimized_median}/{optimized_max}; reference \
             {reference_min}/{reference_median}/{reference_max}; median speedup {:.2}x",
            reference_median as f64 / optimized_median as f64
        );
    }

    #[test]
    fn writer_caps_pathological_output_height_keeping_aspect() {
        let (w, h) = parse_header(&writer_output(10, 20_000, 100, 0)).expect("header");
        assert_eq!(h as usize, MAX_TARGET_HEIGHT);
        assert!(w < 10, "width shrinks with the height cap");
    }

    #[test]
    fn writer_rejects_an_over_wide_source() {
        assert_eq!(
            GrayWriter::new(MAX_SRC_WIDTH + 1, 10, 100, "/t.fim").err(),
            Some(ImageError::TooLarge)
        );
    }

    #[test]
    fn writer_streams_a_large_image_in_batches_reproducing_every_row() {
        // Output big enough for several FIM_FLUSH batches; a striped source
        // (row parity = tone) proves rows land in order across flushes.
        let (w, h) = (480usize, 400usize);
        let mut storage = MemStorage::default();
        let mut writer = GrayWriter::new(w, h, w as u32, "/big.fim").expect("writer");
        for y in 0..h {
            let tone = if y % 2 == 0 { 0u8 } else { 255 };
            writer
                .push_row(&std::vec![tone; w], &mut storage)
                .expect("push");
        }
        writer.finish(&mut storage).expect("finish");
        let fim = storage.files.get("/big.fim").expect("file");
        assert!(fim.len() > 2 * FIM_FLUSH, "spans several flush batches");
        let image = GrayImage::new(w as u16, h as u16, fim[FIM_HEADER..].to_vec()).expect("image");
        for y in 0..h as u16 {
            let want = if y % 2 == 0 { 0 } else { 3 };
            assert_eq!(image.level(0, y), want, "row {y}");
            assert_eq!(image.level(w as u16 - 1, y), want, "row {y} end");
        }
    }

    #[test]
    fn writer_averages_a_downscale_box() {
        // 2x2 source of black+white halves scaled to 1x1: the average is mid
        // gray, which dithers to level 1 or 2 (never 0 or 3).
        let mut storage = MemStorage::default();
        let mut writer = GrayWriter::new(2, 2, 1, "/t.fim").expect("writer");
        writer.push_row(&[0, 255], &mut storage).expect("row");
        writer.push_row(&[0, 255], &mut storage).expect("row");
        writer.finish(&mut storage).expect("finish");
        let fim = storage.files.get("/t.fim").expect("file");
        assert_eq!(parse_header(fim), Some((1, 1)));
        let level = fim.get(FIM_HEADER).map(|b| b >> 6);
        assert!(matches!(level, Some(1 | 2)), "mid gray, got {level:?}");
    }

    #[test]
    fn writer_missing_rows_is_corrupt_and_the_partial_file_is_refused() {
        // A big image that flushed some batches, then failed: finish errors
        // and the partial on-disk file must not pass the reuse probe.
        let mut storage = MemStorage::default();
        let mut writer = GrayWriter::new(480, 400, 480, "/p.fim").expect("writer");
        for _ in 0..300 {
            writer.push_row(&[0u8; 480], &mut storage).expect("row");
        }
        assert_eq!(writer.finish(&mut storage).err(), Some(ImageError::Corrupt));
        assert!(
            storage.files.contains_key("/p.fim"),
            "partial batches exist"
        );
        assert_eq!(
            stored_dims("/p.fim", &mut storage),
            None,
            "a truncated file reads as not-decoded, so a later build retries"
        );
    }

    #[test]
    fn fim_roundtrips_through_storage() {
        let fim = writer_output(6, 3, 100, 0);
        let mut storage = MemStorage::default();
        let id = image_id(0xDEAD_BEEF);
        let path = fim_path("/cache/ab", id);
        assert_eq!(path, "/cache/ab/f/deadbeef.fim", "bucketed by low nibble");
        storage.seed(&path, &fim);
        assert_eq!(
            stored_dims(&path, &mut storage),
            Some((6, 3)),
            "dims probe reads the header"
        );
        let image = load("/cache/ab", id, usize::MAX, &mut storage).expect("load");
        assert_eq!((image.width(), image.height()), (6, 3));
        assert!(!image.has_gray(), "all black is pure BW");
    }

    #[test]
    fn load_refuses_an_image_over_the_byte_budget() {
        let fim = writer_output(6, 3, 100, 0);
        let mut storage = MemStorage::default();
        let id = image_id(1);
        storage.seed(&fim_path("/c", id), &fim);
        let payload = fim.len() - FIM_HEADER;
        assert!(load("/c", id, payload - 1, &mut storage).is_none());
        assert!(load("/c", id, payload, &mut storage).is_some());
    }

    #[test]
    fn load_rejects_a_truncated_or_foreign_file() {
        let mut storage = MemStorage::default();
        storage.seed(&fim_path("/c", image_id(2)), b"F\x01");
        assert!(load("/c", image_id(2), usize::MAX, &mut storage).is_none());
        storage.seed(&fim_path("/c", image_id(3)), b"not a fim file at all");
        assert!(load("/c", image_id(3), usize::MAX, &mut storage).is_none());
        // A header whose promised size disagrees with the payload.
        let mut lying = writer_output(6, 3, 100, 0);
        lying.pop();
        storage.seed(&fim_path("/c", image_id(4)), &lying);
        assert!(load("/c", image_id(4), usize::MAX, &mut storage).is_none());
        assert!(stored_dims(&fim_path("/c", image_id(4)), &mut storage).is_none());
    }

    /// Seed `bytes` into `storage` and hand back a [`Source::File`] over them
    /// — the shape every decoder test consumes.
    fn seeded(storage: &mut MemStorage, bytes: &[u8]) -> Source {
        storage.seed("/src.bin", bytes);
        Source::File {
            path: "/src.bin".to_string(),
            offset: 0,
            len: bytes.len() as u64,
        }
    }

    #[test]
    fn byte_reader_pulls_identically_from_file_and_deflate() {
        // Larger than one PULL_CHUNK so every source refills several times.
        let data: Vec<u8> = (0..3u32 * PULL_CHUNK as u32 + 500)
            .map(|i| (i % 251) as u8)
            .collect();
        let mut storage = MemStorage::default();
        storage.seed("/img.bin", &data);
        let compressed = miniz_oxide::deflate::compress_to_vec(&data, 6);
        storage.seed("/img.z", &compressed);

        let drain = |mut reader: ByteReader, storage: &mut MemStorage| {
            let mut out = Vec::new();
            while let Ok(b) = reader.byte(storage) {
                out.push(b);
            }
            out
        };
        let mut pool = crate::book::inflate::InflatePool::new();
        let from_file = drain(
            ByteReader::new(
                Source::File {
                    path: "/img.bin".to_string(),
                    offset: 0,
                    len: data.len() as u64,
                },
                &mut pool,
            )
            .expect("reader"),
            &mut storage,
        );
        let from_deflate = drain(
            ByteReader::new(
                Source::Deflated {
                    path: "/img.z".to_string(),
                    offset: 0,
                    len: compressed.len() as u64,
                },
                &mut pool,
            )
            .expect("reader"),
            &mut storage,
        );
        assert_eq!(from_file, data);
        assert_eq!(from_deflate, data);
    }

    #[test]
    fn byte_reader_respects_the_file_window() {
        // A Source::File must read only its [offset, offset+len) window — the
        // zip entry, not the surrounding archive.
        let mut storage = MemStorage::default();
        storage.seed("/a.zip", b"xxxxHELLOyyyy");
        let mut pool = crate::book::inflate::InflatePool::new();
        let mut reader = ByteReader::new(
            Source::File {
                path: "/a.zip".to_string(),
                offset: 4,
                len: 5,
            },
            &mut pool,
        )
        .expect("reader");
        let mut out = [0u8; 5];
        reader.exact(&mut storage, &mut out).expect("window");
        assert_eq!(&out, b"HELLO");
        assert!(reader.byte(&mut storage).is_err(), "window is exhausted");
    }

    #[test]
    fn a_truncated_deflated_entry_is_an_error_not_a_hang() {
        let data = std::vec![7u8; 20_000];
        let compressed = miniz_oxide::deflate::compress_to_vec(&data, 6);
        let mut storage = MemStorage::default();
        storage.seed("/img.z", &compressed);
        let mut pool = crate::book::inflate::InflatePool::new();
        let mut reader = ByteReader::new(
            Source::Deflated {
                path: "/img.z".to_string(),
                offset: 0,
                len: (compressed.len() / 2) as u64, // lie: half the stream
            },
            &mut pool,
        )
        .expect("reader");
        let mut total = 0usize;
        let err = loop {
            match reader.byte(&mut storage) {
                Ok(_) => total += 1,
                Err(e) => break e,
            }
            assert!(total <= data.len(), "must terminate");
        };
        assert_eq!(err, ImageError::Corrupt);
    }

    #[test]
    fn band_image_opens_only_a_complete_fim() {
        let fim = writer_output(6, 3, 100, 128);
        let mut storage = MemStorage::default();
        storage.seed(&fim_path("/c", image_id(1)), &fim);
        let band = BandImage::open("/c", image_id(1), &mut storage, |_, _| ToneMap::Keep)
            .expect("complete file");
        assert_eq!((band.width(), band.height()), (6, 3));

        // Truncated (a decode died mid-write): refused, like `stored_dims`.
        let mut partial = fim.clone();
        partial.pop();
        storage.seed(&fim_path("/c", image_id(2)), &partial);
        assert!(BandImage::open("/c", image_id(2), &mut storage, |_, _| ToneMap::Keep).is_none());
        // Missing entirely.
        assert!(BandImage::open("/c", image_id(3), &mut storage, |_, _| ToneMap::Keep).is_none());
    }

    #[test]
    fn band_image_open_hands_the_stored_dims_to_the_tone_resolver() {
        let fim = writer_output(6, 3, 100, 128);
        let mut storage = MemStorage::default();
        storage.seed(&fim_path("/c", image_id(1)), &fim);
        let mut seen = None;
        BandImage::open("/c", image_id(1), &mut storage, |w, h| {
            seen = Some((w, h));
            ToneMap::Keep
        })
        .expect("open");
        assert_eq!(seen, Some((6, 3)));
    }

    #[test]
    fn band_image_gray_flag_reflects_pixels_and_tone() {
        let mut storage = MemStorage::default();
        // Mid-gray content: gray under Keep, not under a collapsing tone.
        storage.seed(&fim_path("/c", image_id(1)), &writer_output(8, 4, 100, 128));
        let kept =
            BandImage::open("/c", image_id(1), &mut storage, |_, _| ToneMap::Keep).expect("open");
        assert!(kept.has_gray());
        let collapsed = BandImage::open("/c", image_id(1), &mut storage, |_, _| ToneMap::Collapse)
            .expect("open");
        assert!(!collapsed.has_gray());
        // Pure black content: no gray even under Keep.
        storage.seed(&fim_path("/c", image_id(2)), &writer_output(8, 4, 100, 0));
        let bw =
            BandImage::open("/c", image_id(2), &mut storage, |_, _| ToneMap::Keep).expect("open");
        assert!(!bw.has_gray());
    }

    #[test]
    fn band_image_reads_tone_mapped_rows_at_any_offset() {
        // Rows striped black/white by parity; a darkening tone must leave
        // them unchanged (no grays), and each row read must land on the
        // stripe its offset names.
        let (w, h) = (480usize, 40u16);
        let mut storage = MemStorage::default();
        let id = image_id(5);
        let mut writer =
            GrayWriter::new(w, h as usize, w as u32, &fim_path("/c", id)).expect("writer");
        for y in 0..h {
            let tone = if y % 2 == 0 { 0u8 } else { 255 };
            writer
                .push_row(&std::vec![tone; w], &mut storage)
                .expect("push");
        }
        writer.finish(&mut storage).expect("finish");

        let band = BandImage::open("/c", id, &mut storage, |_, _| ToneMap::Darken).expect("open");
        let stride = GrayImage::stride(w as u16);
        let mut buf = std::vec![0u8; stride * 3];
        for start in [0u16, 17, h - 3] {
            assert!(
                band.read_rows(start, &mut buf, &mut storage),
                "read {start}"
            );
            for row in 0..3u16 {
                let byte = buf[row as usize * stride];
                let want = if (start + row) % 2 == 0 { 0x00 } else { 0xFF };
                assert_eq!(byte, want, "row {} content", start + row);
            }
        }
        // Past the end: storage cannot produce every byte — refused.
        assert!(!band.read_rows(h - 1, &mut buf, &mut storage));
    }

    #[test]
    fn store_rejects_an_unknown_magic() {
        let mut storage = MemStorage::default();
        let webp = seeded(&mut storage, b"RIFF\x08\0\0\0WEBP");
        assert_eq!(
            store(webp, &mut storage, 100, "/x.fim").err(),
            Some(ImageError::Unsupported)
        );
        let broken_gif = seeded(&mut storage, b"GIF89a...");
        assert_eq!(
            store(broken_gif, &mut storage, 100, "/x.fim").err(),
            Some(ImageError::Corrupt)
        );
        let empty = seeded(&mut storage, b"");
        assert_eq!(
            store(empty, &mut storage, 100, "/x.fim").err(),
            Some(ImageError::Corrupt)
        );
        assert!(
            !storage.files.contains_key("/x.fim"),
            "nothing written for a non-image"
        );
    }
}
