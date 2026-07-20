//! A minimal, streaming ZIP reader — just enough of the format to read an
//! EPUB's text on a device with ~380 KB of RAM.
//!
//! Scope, and why each choice is forced by the target:
//! - **Central-directory driven.** The directory at the file tail is the
//!   authoritative entry list (real EPUBs set the streaming "data descriptor"
//!   flag, so local headers alone can't be trusted for sizes). Finding it needs
//!   the file length — hence [`Storage::len`].
//! - **Directory parsed in a rolling buffer, entries filtered to content
//!   documents.** An image-heavy book has thousands of image/font entries;
//!   keeping them all would exhaust the heap. Only the markup and stylesheet
//!   entries ([`is_content`]) stay resident; binary entries (images) live in
//!   a compact hash index built during the same walk, with a directory
//!   re-scan as the verified fallback ([`Archive::raw_entry`]).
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

use ferris_hal::{AsyncStorage, StorageError};

use crate::book::inflate::InflatePool;

pub use reader::EntryReader;

/// A parsed ZIP central directory: the content entries and the file they live
/// in. Reading an entry re-opens the file through [`Storage`], so an `Archive`
/// is cheap to hold (no file handle, no buffered data).
pub struct Archive {
    path: String,
    entries: Vec<Entry>,
    /// Central-directory location, kept so a *binary* entry can still be found
    /// by re-scanning the directory when the compact index below misses.
    eocd: Eocd,
    /// Compact index of the decodable binary entries (images), built during
    /// the same directory walk that collects the content entries: a name hash
    /// plus the location fields — ~16 bytes per image instead of its name, so
    /// a 600-image book costs ~10 KB, not ~40 KB of `String`s. Looked up by
    /// hash and *verified against the local file header's name* before use, so
    /// a hash collision degrades to the slow directory re-scan, never to the
    /// wrong image. Capped at [`MAX_BINARY_INDEX`]; entries beyond the cap
    /// fall back to the re-scan too.
    binary_index: Vec<BinEntry>,
}

/// One indexed binary entry: FNV-1a hash of its full name, plus the fields
/// needed to open it.
struct BinEntry {
    name_hash: u32,
    name_len: u16,
    method: u16,
    encrypted: bool,
    comp_size: u64,
    local_offset: u64,
}

/// Most binary entries the compact index holds (~32 KB worst case).
const MAX_BINARY_INDEX: usize = 2048;

/// FNV-1a over an entry name, for the compact binary index.
fn name_hash(name: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in name.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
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
    vec.try_reserve(additional).map_err(|_| {
        crate::book::inflate::mark_sized(25, additional);
        ZipError::OutOfMemory
    })
}

/// Allocate a zeroed byte buffer of `len` fallibly.
fn alloc_bytes(len: usize) -> Result<Vec<u8>, ZipError> {
    crate::book::inflate::mark_sized(2, len);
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
    pub async fn open(
        path: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> Result<Self, ZipError> {
        let size = storage.len(path).await?;
        let eocd = find_eocd(path, size, storage).await?;
        let (entries, binary_index) = read_directory(path, &eocd, storage).await?;
        Ok(Self {
            path: String::from(path),
            entries,
            eocd,
            binary_index,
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

    /// The name of the entry at `index` (the inverse of
    /// [`entry_index`](Archive::entry_index)).
    #[must_use]
    pub fn entry_name(&self, index: usize) -> Option<&str> {
        self.entries.get(index).map(|e| e.name.as_str())
    }

    /// Read a whole (small) entry into memory — for the container manifest and
    /// the OPF, which are a few KB. `cap` bounds the decompressed size so a
    /// hostile entry can't exhaust the heap.
    pub async fn read_small(
        &self,
        name: &str,
        cap: usize,
        storage: &mut (impl AsyncStorage + ?Sized),
        pool: &mut InflatePool,
    ) -> Result<Vec<u8>, ZipError> {
        let mut out = Vec::new();
        let mut fail: Option<ZipError> = None;
        self.stream(name, storage, pool, &mut |chunk| {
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
        })
        .await?;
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
    pub async fn stream(
        &self,
        name: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
        pool: &mut InflatePool,
        sink: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Result<(), ZipError> {
        let mut reader = self.open_entry(name, storage, pool).await?;
        let result = loop {
            match reader.pump(storage, sink).await {
                Ok(true) => {}
                Ok(false) => break Ok(()),
                Err(e) => break Err(e),
            }
        };
        // The window goes back for the next open-time read (or the build).
        reader.reclaim(pool);
        result
    }

    /// Begin a resumable, one-step-at-a-time decode of an entry. Each
    /// [`EntryReader::pump`] reads at most one compressed chunk and emits one
    /// decompressed block, so a caller can flush that block to storage between
    /// pumps without ever holding two `&mut Storage` borrows at once.
    pub async fn open_entry(
        &self,
        name: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
        pool: &mut InflatePool,
    ) -> Result<EntryReader, ZipError> {
        let entry = self.entry(name).ok_or(ZipError::NotFound)?;
        self.open_entry_ref(entry, storage, pool).await
    }

    /// Like [`open_entry`](Archive::open_entry) but addressed by the entry index
    /// (from [`entry_index`](Archive::entry_index)), so a caller holding indices
    /// need not carry the entry names too.
    pub async fn open_entry_at(
        &self,
        index: usize,
        storage: &mut (impl AsyncStorage + ?Sized),
        pool: &mut InflatePool,
    ) -> Result<EntryReader, ZipError> {
        let entry = self.entries.get(index).ok_or(ZipError::NotFound)?;
        self.open_entry_ref(entry, storage, pool).await
    }

    async fn open_entry_ref(
        &self,
        entry: &Entry,
        storage: &mut (impl AsyncStorage + ?Sized),
        pool: &mut InflatePool,
    ) -> Result<EntryReader, ZipError> {
        if entry.encrypted {
            return Err(ZipError::Unsupported);
        }
        if entry.method != METHOD_STORE && entry.method != METHOD_DEFLATE {
            return Err(ZipError::Unsupported);
        }
        let data_start = self.entry_data_start(entry, storage).await?;
        EntryReader::new(
            self.path.clone(),
            entry.method,
            entry.comp_size,
            data_start,
            pool,
        )
    }

    fn entry(&self, name: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.name == name)
    }

    /// An entry's raw bytes for a *binary* consumer (the image decoder), as a
    /// byte-window descriptor into the archive file — never buffered here. A
    /// STOREd entry's window is its data verbatim; a DEFLATEd one's window is
    /// its compressed stream, which the consumer inflates as it pulls.
    ///
    /// Binary entries are *not* in the resident entry list (holding thousands
    /// of image names would exhaust the device heap — the reason the list is
    /// filtered), so a miss re-scans the central directory from storage: a
    /// bounded rolling read, paid once per unique image at cache-build time.
    pub async fn raw_entry(
        &self,
        name: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> Result<RawEntry, ZipError> {
        let found;
        let entry = match self.entry(name) {
            Some(entry) => entry,
            None => {
                // Fast path: the compact index (name-verified). Fallback: a
                // full central-directory re-scan.
                found = match self.indexed_entry(name, storage).await? {
                    Some(entry) => entry,
                    None => scan_for(&self.path, &self.eocd, name, storage)
                        .await?
                        .ok_or(ZipError::NotFound)?,
                };
                &found
            }
        };
        if entry.encrypted {
            return Err(ZipError::Unsupported);
        }
        let make = match entry.method {
            METHOD_STORE => RawEntry::Stored,
            METHOD_DEFLATE => RawEntry::Deflated,
            _ => return Err(ZipError::Unsupported),
        };
        let offset = self.entry_data_start(entry, storage).await?;
        Ok(make(EntryWindow {
            path: self.path.clone(),
            offset,
            len: entry.comp_size,
        }))
    }

    /// Locate a binary entry by its FNV-1a name hash — the image content id the
    /// cache keys off (`id == name_hash(entry name)`). For the reader's
    /// post-build image backfill, which knows a dropped image only by its id
    /// (from the cached block record), never its name. Uses the compact binary
    /// index alone, so it costs no directory re-scan; `None` when no indexed
    /// entry hashes to `id`. Unlike [`raw_entry`](Self::raw_entry) it cannot
    /// verify the entry's name (the caller has none), so a 32-bit hash
    /// collision would decode the colliding image instead — harmless (one
    /// wrong picture, vanishingly rare), never a crash. Entries past
    /// [`MAX_BINARY_INDEX`] aren't indexed and so aren't backfillable, matching
    /// the decode path that also skipped them.
    pub async fn raw_entry_by_id(
        &self,
        id: u32,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> Result<Option<RawEntry>, ZipError> {
        let Some(hit) = self.binary_index.iter().find(|e| e.name_hash == id) else {
            return Ok(None);
        };
        if hit.encrypted {
            return Ok(None);
        }
        let make = match hit.method {
            METHOD_STORE => RawEntry::Stored,
            METHOD_DEFLATE => RawEntry::Deflated,
            _ => return Ok(None),
        };
        let entry = Entry {
            name: String::new(),
            method: hit.method,
            encrypted: hit.encrypted,
            comp_size: hit.comp_size,
            local_offset: hit.local_offset,
        };
        let offset = self.entry_data_start(&entry, storage).await?;
        Ok(Some(make(EntryWindow {
            path: self.path.clone(),
            offset,
            len: hit.comp_size,
        })))
    }

    /// Look `name` up in the compact binary index and — on a hash hit —
    /// verify the name stored in the entry's local file header matches, so a
    /// hash collision can never serve the wrong bytes. `Ok(None)` = not
    /// indexed (or a collision): the caller re-scans the directory.
    async fn indexed_entry(
        &self,
        name: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> Result<Option<Entry>, ZipError> {
        let hash = name_hash(name);
        let hit = self
            .binary_index
            .iter()
            .find(|e| e.name_hash == hash && usize::from(e.name_len) == name.len());
        let Some(hit) = hit else {
            return Ok(None);
        };
        // Verify against the local header's name (it follows the fixed 30-byte
        // header). A short or non-matching read is a collision/corruption:
        // report "not indexed" and let the scan decide.
        let mut header = [0u8; LOCAL_HEADER_LEN + MAX_VERIFY_NAME];
        let want = LOCAL_HEADER_LEN + usize::from(hit.name_len).min(MAX_VERIFY_NAME);
        let Some(buf) = header.get_mut(..want) else {
            return Ok(None);
        };
        let n = storage.read_at(&self.path, hit.local_offset, buf).await?;
        if n < want || u32_le(&header, 0) != Some(SIG_LOCAL) {
            return Ok(None);
        }
        let stored = header.get(LOCAL_HEADER_LEN..want).unwrap_or(&[]);
        let expect = name.as_bytes().get(..stored.len()).unwrap_or(&[]);
        if stored != expect {
            return Ok(None); // hash collision: fall back to the scan
        }
        Ok(Some(Entry {
            name: String::from(name),
            method: hit.method,
            encrypted: hit.encrypted,
            comp_size: hit.comp_size,
            local_offset: hit.local_offset,
        }))
    }

    /// The byte offset where an entry's (compressed) data begins. The local
    /// header repeats the name/extra lengths, which may differ from the central
    /// directory's, so they must be read here rather than assumed.
    async fn entry_data_start(
        &self,
        entry: &Entry,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> Result<u64, ZipError> {
        let mut header = [0u8; LOCAL_HEADER_LEN];
        let n = storage
            .read_at(&self.path, entry.local_offset, &mut header)
            .await?;
        if n < LOCAL_HEADER_LEN || u32_le(&header, 0) != Some(SIG_LOCAL) {
            return Err(ZipError::Corrupt);
        }
        let name_len = u16_le(&header, 26).ok_or(ZipError::Corrupt)? as u64;
        let extra_len = u16_le(&header, 28).ok_or(ZipError::Corrupt)? as u64;
        Ok(entry.local_offset + LOCAL_HEADER_LEN as u64 + name_len + extra_len)
    }
}

/// An entry's raw bytes, per [`Archive::raw_entry`]: a byte window of the
/// archive file, tagged with whether those bytes still need inflating.
pub enum RawEntry {
    /// The exact (uncompressed) byte window of a STOREd entry.
    Stored(EntryWindow),
    /// The compressed byte window of a DEFLATEd entry (raw DEFLATE stream).
    Deflated(EntryWindow),
}

/// A byte range of the archive file on storage.
pub struct EntryWindow {
    pub path: String,
    pub offset: u64,
    pub len: u64,
}

/// One entry we keep: a markup/manifest document, stylesheet, or decodable
/// image, with the fields needed to locate and decompress it. Fonts and other
/// binary entries are filtered out at parse time.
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
pub(crate) const IN_CHUNK: usize = 4096;
/// Decompressed output granularity handed to the sink.
pub(crate) const OUT_CHUNK: usize = 8192;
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
async fn find_eocd(
    path: &str,
    size: u64,
    storage: &mut (impl AsyncStorage + ?Sized),
) -> Result<Eocd, ZipError> {
    if size < EOCD_LEN as u64 {
        return Err(ZipError::NotAZip);
    }
    let scan = (size.min(EOCD_SCAN as u64)) as usize;
    let mut tail = alloc_bytes(scan)?;
    let start = size - scan as u64;
    let n = storage.read_at(path, start, &mut tail).await?;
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

/// Walk the central directory in a rolling buffer, keeping the content
/// entries by name and indexing the decodable binary entries compactly (one
/// walk serves both). Never buffers more than one chunk plus one header at a
/// time.
async fn read_directory(
    path: &str,
    eocd: &Eocd,
    storage: &mut (impl AsyncStorage + ?Sized),
) -> Result<(Vec<Entry>, Vec<BinEntry>), ZipError> {
    let mut entries = Vec::new();
    let mut index = Vec::new();
    let mut failure = None;
    scan_directory(path, eocd, storage, &mut |name, entry| {
        if is_content(name) {
            if reserve(&mut entries, 1).is_err() {
                failure = Some(ZipError::OutOfMemory);
                return false;
            }
            entries.push(Entry {
                name: String::from(name),
                ..entry
            });
        } else if is_decodable_image(name) && index.len() < MAX_BINARY_INDEX {
            // Index growth is best-effort: past the cap (or on OOM) lookups
            // fall back to the directory re-scan.
            if index.try_reserve(1).is_ok() {
                index.push(BinEntry {
                    name_hash: name_hash(name),
                    name_len: name.len().min(usize::from(u16::MAX)) as u16,
                    method: entry.method,
                    encrypted: entry.encrypted,
                    comp_size: entry.comp_size,
                    local_offset: entry.local_offset,
                });
            }
        }
        true
    })
    .await?;
    match failure {
        Some(err) => Err(err),
        None => Ok((entries, index)),
    }
}

/// Find one entry by exact name with a fresh directory scan — the on-demand
/// lookup for binary entries the resident list deliberately omits.
async fn scan_for(
    path: &str,
    eocd: &Eocd,
    wanted: &str,
    storage: &mut (impl AsyncStorage + ?Sized),
) -> Result<Option<Entry>, ZipError> {
    let mut hit = None;
    scan_directory(path, eocd, storage, &mut |name, entry| {
        if name == wanted {
            hit = Some(Entry {
                name: String::from(name),
                ..entry
            });
            return false; // stop the walk
        }
        true
    })
    .await?;
    Ok(hit)
}

/// Stream every central-directory record to `visit` (name + located entry, the
/// name only valid for the call) in a rolling buffer — one chunk plus one
/// header resident at a time. `visit` returns `false` to stop early. Records
/// with zip64 sentinels or a non-UTF-8 name are skipped, not surfaced.
async fn scan_directory(
    path: &str,
    eocd: &Eocd,
    storage: &mut (impl AsyncStorage + ?Sized),
    visit: &mut dyn FnMut(&str, Entry) -> bool,
) -> Result<(), ZipError> {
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
        )
        .await?;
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
        )
        .await?;
        if buf.len() < total {
            return Err(ZipError::Corrupt);
        }
        let name_bytes = buf.get(CDIR_HEADER_LEN..CDIR_HEADER_LEN + name_len);
        if let Some(name) = name_bytes.and_then(|b| core::str::from_utf8(b).ok()) {
            if comp_size != ZIP64_SENTINEL
                && uncomp_size != ZIP64_SENTINEL
                && local_offset != ZIP64_SENTINEL
            {
                let keep_going = visit(
                    name,
                    Entry {
                        name: String::new(),
                        method,
                        encrypted: flags & FLAG_ENCRYPTED != 0,
                        comp_size: comp_size as u64,
                        local_offset: local_offset as u64,
                    },
                );
                if !keep_going {
                    return Ok(());
                }
            }
        }
        buf.drain(..total);
    }
    Ok(())
}

/// Grow `buf` to at least `need` bytes by pulling more of the central directory
/// from storage (bounded by its declared size). A short read before `need` is
/// left for the caller to detect.
async fn fill(
    path: &str,
    eocd: &Eocd,
    buf: &mut Vec<u8>,
    dir_read: &mut u64,
    chunk: &mut [u8],
    need: usize,
    storage: &mut (impl AsyncStorage + ?Sized),
) -> Result<(), ZipError> {
    while buf.len() < need && *dir_read < eocd.directory_size {
        let want = (eocd.directory_size - *dir_read).min(chunk.len() as u64) as usize;
        // `want <= chunk.len()`, so this borrows the whole prefix; `.get_mut`
        // keeps it panic-free.
        let Some(dst) = chunk.get_mut(..want) else {
            break;
        };
        let n = storage
            .read_at(path, eocd.directory_offset + *dir_read, dst)
            .await?;
        if n == 0 {
            break;
        }
        reserve(buf, n)?;
        buf.extend_from_slice(chunk.get(..n).unwrap_or(&[]));
        *dir_read += n as u64;
    }
    Ok(())
}

/// Entries kept *resident*: the markup and manifest documents plus the
/// stylesheets the decoder reads for class/inline emphasis. Images are
/// deliberately not kept — an image-heavy manifest has thousands of them, and
/// their names alone would exhaust the device heap; [`Archive::raw_entry`]
/// finds them by re-scanning the directory on demand instead. Fonts, JS and
/// the rest are simply never looked up.
fn is_content(name: &str) -> bool {
    const EXTS: &[&str] = &[".xhtml", ".html", ".htm", ".opf", ".xml", ".ncx", ".css"];
    EXTS.iter().any(|ext| ends_with_ci(name, ext))
}

/// Whether a name looks like an image the decode pipeline handles — what the
/// compact binary index covers.
fn is_decodable_image(name: &str) -> bool {
    const EXTS: &[&str] = &[".jpg", ".jpeg", ".png"];
    EXTS.iter().any(|ext| ends_with_ci(name, ext))
}

/// Longest name prefix verified against the local header on an index hit.
/// Real entry names are shorter; a longer one only weakens the check to its
/// first bytes (the length is compared exactly regardless).
const MAX_VERIFY_NAME: usize = 96;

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
    use ferris_hal::Storage;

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
        crate::book::drive(
            archive.stream(name, storage, &mut InflatePool::new(), &mut |chunk| {
                out.extend_from_slice(chunk);
                true
            }),
        )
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
        let archive = crate::book::drive(Archive::open("/book.epub", &mut storage)).expect("open");
        assert_eq!(
            read_all(&archive, "OPS/a.xhtml", &mut storage),
            b"stored bytes"
        ); // STORE
        assert_eq!(read_all(&archive, "OPS/b.xhtml", &mut storage), big); // DEFLATE
    }

    #[test]
    fn keeps_markup_and_css_resident_and_finds_images_by_directory_scan() {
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
        let archive = crate::book::drive(Archive::open("/book.epub", &mut storage)).expect("open");
        assert!(archive.has("OPS/ch1.xhtml"));
        assert!(
            archive.has("OPS/style.css"),
            "stylesheets are kept for emphasis"
        );
        // Images are not resident (thousands of them would exhaust the device
        // heap) but resolve on demand through the directory re-scan.
        assert!(
            !archive.has("images/cover.jpg"),
            "images stay out of the resident list"
        );
        assert!(
            crate::book::drive(archive.raw_entry("images/cover.jpg", &mut storage)).is_ok(),
            "the on-demand scan still finds them"
        );
        assert!(
            crate::book::drive(archive.raw_entry("fonts/serif.otf", &mut storage)).is_ok(),
            "the scan is name-based, not extension-filtered"
        );
        assert_eq!(
            crate::book::drive(archive.raw_entry("images/missing.jpg", &mut storage)).err(),
            Some(ZipError::NotFound)
        );
    }

    #[test]
    fn raw_entry_windows_stored_and_deflated_entries_without_buffering() {
        // `build_zip` stores even entries and deflates odd ones.
        let payload = b"\xFF\xD8fake jpeg payload".repeat(50);
        let mut storage = MemStorage::default();
        storage.seed(
            "/book.epub",
            &build_zip(&[("a.jpg", payload.as_slice()), ("b.png", payload.as_slice())]),
        );
        let archive = crate::book::drive(Archive::open("/book.epub", &mut storage)).expect("open");
        match crate::book::drive(archive.raw_entry("a.jpg", &mut storage)).expect("stored") {
            RawEntry::Stored(w) => {
                assert_eq!(w.len as usize, payload.len(), "STORE keeps the exact size");
                let mut window = std::vec![0u8; w.len as usize];
                Storage::read_at(&mut storage, &w.path, w.offset, &mut window).expect("window");
                assert_eq!(window, payload, "offset addresses the entry bytes");
            }
            RawEntry::Deflated(_) => panic!("a STOREd entry must not read as deflated"),
        }
        match crate::book::drive(archive.raw_entry("b.png", &mut storage)).expect("deflated") {
            RawEntry::Deflated(w) => {
                // The window is the *compressed* stream; inflating it yields
                // the payload (the image reader does this incrementally).
                let mut compressed = std::vec![0u8; w.len as usize];
                Storage::read_at(&mut storage, &w.path, w.offset, &mut compressed).expect("window");
                let inflated = miniz_oxide::inflate::decompress_to_vec(&compressed)
                    .expect("valid deflate stream");
                assert_eq!(inflated, payload);
            }
            RawEntry::Stored(_) => panic!("a DEFLATEd entry must read as deflated"),
        }
        assert_eq!(
            crate::book::drive(archive.raw_entry("missing.png", &mut storage)).err(),
            Some(ZipError::NotFound)
        );
    }

    #[test]
    fn missing_entry_is_not_found() {
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &build_zip(&[("OPS/ch1.xhtml", b"<p>hi</p>")]));
        let archive = crate::book::drive(Archive::open("/book.epub", &mut storage)).expect("open");
        let mut sink = |_: &[u8]| true;
        assert_eq!(
            crate::book::drive(archive.stream(
                "nope",
                &mut storage,
                &mut InflatePool::new(),
                &mut sink
            )),
            Err(ZipError::NotFound)
        );
    }

    #[test]
    fn non_zip_is_rejected() {
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", b"not a zip file at all, just some bytes");
        assert!(matches!(
            crate::book::drive(Archive::open("/book.epub", &mut storage)),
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
