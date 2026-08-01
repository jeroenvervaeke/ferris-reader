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
    /// plus the location fields — 12 bytes per image instead of its name, so
    /// a 600-image book costs ~10 KB, not ~40 KB of `String`s. Looked up by
    /// hash and *verified against the local file header's name* before use, so
    /// a hash collision degrades to the slow directory re-scan, never to the
    /// wrong image. Capped at [`MAX_BINARY_INDEX`]; a pending batch beyond the
    /// cap replaces unneeded slots in one directory walk.
    binary_index: Vec<BinEntry>,
    /// Hash/length keys requested by the current XHTML batch. The first miss
    /// refills them together, keeping the common indexed path synchronous.
    pending_keys: Vec<u64>,
}

/// One indexed binary entry: FNV-1a hash of its full name, plus the fields
/// needed to open it.
#[derive(Clone, Copy)]
#[repr(C)]
struct BinEntry {
    name_hash: u32,
    /// Low 31 bits are compressed size; bit 31 selects DEFLATE over STORE.
    comp_method: u32,
    local_offset: u32,
}

#[cfg(target_arch = "riscv32")]
const _: [(); 12] = [(); core::mem::size_of::<BinEntry>()];

const BIN_DEFLATE: u32 = 1 << 31;
const BIN_SIZE_MASK: u32 = !BIN_DEFLATE;

impl BinEntry {
    fn method(self) -> u16 {
        if self.comp_method & BIN_DEFLATE == 0 {
            METHOD_STORE
        } else {
            METHOD_DEFLATE
        }
    }

    fn comp_size(self) -> u64 {
        u64::from(self.comp_method & BIN_SIZE_MASK)
    }
}

/// Most binary entries the compact index holds (48 KiB worst case).
const MAX_BINARY_INDEX: usize = 4096;

/// The image source id: FNV-1a over an entry name with the `alt` tag bit free.
fn name_hash(name: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in name.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    crate::doc::ImageId::source_hash(hash)
}

fn bin_key(hash: u32, name_len: u16) -> u64 {
    (u64::from(hash) << 16) | u64::from(name_len)
}

fn index_has_key(index: &[BinEntry], key: u64) -> bool {
    let hash = (key >> 16) as u32;
    index
        .binary_search_by_key(&hash, |entry| entry.name_hash)
        .is_ok()
}

fn pending_has_hash(keys: &[u64], hash: u32) -> bool {
    let start = keys.partition_point(|key| (*key >> 16) < u64::from(hash));
    keys.get(start)
        .is_some_and(|key| (*key >> 16) as u32 == hash)
}

fn binary_entry(name: &str, entry: &Entry) -> Option<BinEntry> {
    if entry.encrypted {
        return None;
    }
    let comp_size = u32::try_from(entry.comp_size).ok()?;
    if comp_size > BIN_SIZE_MASK {
        return None;
    }
    let method = match entry.method {
        METHOD_STORE => 0,
        METHOD_DEFLATE => BIN_DEFLATE,
        _ => return None,
    };
    Some(BinEntry {
        name_hash: name_hash(name),
        comp_method: comp_size | method,
        local_offset: u32::try_from(entry.local_offset).ok()?,
    })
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

fn try_string(value: &str) -> Result<String, ZipError> {
    let mut owned = String::new();
    owned
        .try_reserve_exact(value.len())
        .map_err(|_| ZipError::OutOfMemory)?;
    owned.push_str(value);
    Ok(owned)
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
        Self::open_with_binary_index(path, storage, true).await
    }

    /// Open only the named content entries. Image lookups fall back to the
    /// existing on-demand directory scan, avoiding the large index allocation
    /// when a fragmented reader heap is resuming background work.
    pub(super) async fn open_unindexed(
        path: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> Result<Self, ZipError> {
        Self::open_with_binary_index(path, storage, false).await
    }

    async fn open_with_binary_index(
        path: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
        index_binaries: bool,
    ) -> Result<Self, ZipError> {
        let size = storage.len(path).await?;
        let eocd = find_eocd(path, size, storage).await?;
        let (entries, binary_index) = read_directory(path, &eocd, storage, index_binaries).await?;
        Ok(Self {
            path: try_string(path)?,
            entries,
            eocd,
            binary_index,
            pending_keys: Vec::new(),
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

    /// Validate the ordinary spec-shaped `mimetype` entry in one storage read.
    /// `None` asks the caller to use the general stream for a compressed or
    /// nonstandard legacy entry.
    pub async fn stored_mimetype_is_valid(
        &self,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> Result<Option<bool>, ZipError> {
        const NAME: &[u8] = b"mimetype";
        const VALUE: &[u8] = b"application/epub+zip";
        const LEN: usize = LOCAL_HEADER_LEN + NAME.len() + VALUE.len();

        let Some(entry) = self.entry("mimetype") else {
            return Ok(None);
        };
        if entry.encrypted || entry.method != METHOD_STORE || entry.comp_size != VALUE.len() as u64
        {
            return Ok(None);
        }
        let mut bytes = [0; LEN];
        if storage
            .read_at(&self.path, entry.local_offset, &mut bytes)
            .await?
            != bytes.len()
            || u32_le(&bytes, 0) != Some(SIG_LOCAL)
            || u16_le(&bytes, 8) != Some(METHOD_STORE)
            || u16_le(&bytes, 26) != u16::try_from(NAME.len()).ok()
            || u16_le(&bytes, 28) != Some(0)
            || bytes.get(LOCAL_HEADER_LEN..LOCAL_HEADER_LEN + NAME.len()) != Some(NAME)
        {
            return Ok(None);
        }
        Ok(Some(
            bytes.get(LOCAL_HEADER_LEN + NAME.len()..) == Some(VALUE),
        ))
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
            try_string(&self.path)?,
            entry.method,
            entry.comp_size,
            data_start,
            pool,
        )
    }

    fn entry(&self, name: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.name == name)
    }

    pub(super) fn path(&self) -> &str {
        &self.path
    }

    /// Release an oversized index once a section's image locators are queued.
    /// Later sections refill their requested batch in one directory walk.
    pub(super) fn release_large_binary_index(&mut self) {
        if self.binary_index.len() > 2048 {
            self.binary_index = Vec::new();
        }
    }

    /// Ensure every requested image that fits the fixed resident budget is in
    /// the compact index. A batch beyond the initial cap costs one directory
    /// walk; matching entries replace slots the batch does not need, so memory
    /// stays at the 48 KiB ceiling.
    pub(super) fn prepare_entries<'a, I>(&mut self, names: I) -> Result<(), ZipError>
    where
        I: Clone + Iterator<Item = &'a str>,
    {
        let needs_refill = names.clone().any(|name| {
            u16::try_from(name.len()).is_ok_and(|name_len| {
                !index_has_key(&self.binary_index, bin_key(name_hash(name), name_len))
            })
        });
        if !needs_refill {
            self.pending_keys = Vec::new();
            return Ok(());
        }
        self.pending_keys.clear();
        reserve(&mut self.pending_keys, names.clone().count())?;
        for name in names {
            if let Ok(name_len) = u16::try_from(name.len()) {
                self.pending_keys.push(bin_key(name_hash(name), name_len));
            }
        }
        self.pending_keys.sort_unstable();
        self.pending_keys.dedup();
        self.binary_index
            .try_reserve(
                self.pending_keys
                    .len()
                    .min(MAX_BINARY_INDEX - self.binary_index.len()),
            )
            .map_err(|_| ZipError::OutOfMemory)
    }

    async fn refill_pending(
        &mut self,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> Result<(), ZipError> {
        let wanted = &self.pending_keys;
        let mut victim = self.binary_index.len();
        let index = &mut self.binary_index;
        scan_directory(&self.path, &self.eocd, storage, &mut |name, entry| {
            let Ok(name_len) = u16::try_from(name.len()) else {
                return true;
            };
            let key = bin_key(name_hash(name), name_len);
            if wanted.binary_search(&key).is_err() {
                return true;
            }
            let Some(found) = binary_entry(name, &entry) else {
                return true;
            };
            // The directory walk sees the whole requested batch, including
            // entries already resident so their slots are protected below.
            // Do not spend another slot on those same central entries.
            if index
                .iter()
                .any(|entry| entry.local_offset == found.local_offset)
            {
                return true;
            }
            if index.len() < MAX_BINARY_INDEX {
                if index.try_reserve(1).is_ok() {
                    index.push(found);
                }
                return true;
            }
            while victim > 0 {
                victim -= 1;
                let Some(slot) = index.get_mut(victim) else {
                    break;
                };
                if !pending_has_hash(wanted, slot.name_hash) {
                    *slot = found;
                    break;
                }
            }
            true
        })
        .await?;
        index.sort_unstable_by_key(|entry| entry.name_hash);
        self.pending_keys = Vec::new();
        Ok(())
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
    #[cfg(test)]
    pub async fn raw_entry(
        &mut self,
        name: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> Result<RawEntry, ZipError> {
        Ok(self
            .raw_entry_location(name, storage)
            .await?
            .with_path(self.path.clone()))
    }

    /// Locate a binary entry without copying the archive path. The cache
    /// builder keeps this compact locator with a queued image, so its later
    /// pixel decode cannot trigger another directory lookup.
    pub(super) async fn raw_entry_location(
        &mut self,
        name: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> Result<RawEntryLocation, ZipError> {
        if let Some(entry) = self.entry(name) {
            let offset = self.entry_data_start(entry, storage).await?;
            return raw_location(entry.method, entry.encrypted, entry.comp_size, offset);
        }
        // The verified index read already has the local header, including the
        // data offset. Only a true miss pays a central-directory scan.
        if let Some((entry, offset)) = self.indexed_entry(name, storage).await? {
            return raw_location(entry.method, entry.encrypted, entry.comp_size, offset);
        }
        let key = u16::try_from(name.len())
            .ok()
            .map(|name_len| bin_key(name_hash(name), name_len));
        if key.is_some_and(|key| self.pending_keys.binary_search(&key).is_ok()) {
            self.refill_pending(storage).await?;
            if let Some((entry, offset)) = self.indexed_entry(name, storage).await? {
                return raw_location(entry.method, entry.encrypted, entry.comp_size, offset);
            }
        }
        let entry = scan_for(&self.path, &self.eocd, name, storage)
            .await?
            .ok_or(ZipError::NotFound)?;
        let offset = self.entry_data_start(&entry, storage).await?;
        raw_location(entry.method, entry.encrypted, entry.comp_size, offset)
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
        let Ok(at) = self
            .binary_index
            .binary_search_by_key(&id, |entry| entry.name_hash)
        else {
            return Ok(None);
        };
        let Some(&hit) = self.binary_index.get(at) else {
            return Ok(None);
        };
        let make = match hit.method() {
            METHOD_STORE => RawEntry::Stored,
            METHOD_DEFLATE => RawEntry::Deflated,
            _ => return Ok(None),
        };
        let entry = Entry {
            name: String::new(),
            method: hit.method(),
            encrypted: false,
            comp_size: hit.comp_size(),
            local_offset: u64::from(hit.local_offset),
        };
        let offset = self.entry_data_start(&entry, storage).await?;
        Ok(Some(make(EntryWindow {
            path: try_string(&self.path)?,
            offset,
            len: hit.comp_size(),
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
    ) -> Result<Option<(Entry, u64)>, ZipError> {
        let hash = name_hash(name);
        let start = self
            .binary_index
            .partition_point(|entry| entry.name_hash < hash);
        for &hit in self
            .binary_index
            .get(start..)
            .unwrap_or(&[])
            .iter()
            .take_while(|entry| entry.name_hash == hash)
        {
            let Some(data_start) = self.verify_indexed_name(name, hit, storage).await? else {
                continue;
            };
            return Ok(Some((
                Entry {
                    name: try_string(name)?,
                    method: hit.method(),
                    encrypted: false,
                    comp_size: hit.comp_size(),
                    local_offset: u64::from(hit.local_offset),
                },
                data_start,
            )));
        }
        Ok(None)
    }

    /// Verify the complete local-header name, not just its prefix, and return
    /// the data offset from that same header read. A collision can therefore
    /// only cause a fallback scan, never select another image.
    async fn verify_indexed_name(
        &self,
        name: &str,
        hit: BinEntry,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> Result<Option<u64>, ZipError> {
        let prefix_len = name.len().min(MAX_VERIFY_NAME);
        let mut header = [0u8; LOCAL_HEADER_LEN + MAX_VERIFY_NAME];
        let want = LOCAL_HEADER_LEN + prefix_len;
        let n = storage
            .read_at(
                &self.path,
                u64::from(hit.local_offset),
                header.get_mut(..want).unwrap_or(&mut []),
            )
            .await?;
        if n < want || u32_le(&header, 0) != Some(SIG_LOCAL) {
            return Ok(None);
        }
        let local_name_len = u16_le(&header, 26).ok_or(ZipError::Corrupt)? as usize;
        let extra_len = u16_le(&header, 28).ok_or(ZipError::Corrupt)? as u64;
        if local_name_len != name.len()
            || header.get(LOCAL_HEADER_LEN..want) != name.as_bytes().get(..prefix_len)
        {
            return Ok(None);
        }
        let mut checked = prefix_len;
        let mut chunk = [0u8; MAX_VERIFY_NAME];
        while checked < name.len() {
            let take = (name.len() - checked).min(chunk.len());
            let got = storage
                .read_at(
                    &self.path,
                    u64::from(hit.local_offset) + LOCAL_HEADER_LEN as u64 + checked as u64,
                    chunk.get_mut(..take).unwrap_or(&mut []),
                )
                .await?;
            if got < take || chunk.get(..take) != name.as_bytes().get(checked..checked + take) {
                return Ok(None);
            }
            checked += take;
        }
        Ok(Some(
            u64::from(hit.local_offset)
                + LOCAL_HEADER_LEN as u64
                + local_name_len as u64
                + extra_len,
        ))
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

/// A raw entry without the archive path duplicated. Queued image jobs retain
/// this fixed-size locator and ask the owning archive for a path only when the
/// decoder starts.
#[derive(Clone, Copy)]
pub(super) enum RawEntryLocation {
    Stored { offset: u64, len: u64 },
    Deflated { offset: u64, len: u64 },
}

impl RawEntryLocation {
    #[cfg(test)]
    fn with_path(self, path: String) -> RawEntry {
        match self {
            Self::Stored { offset, len } => RawEntry::Stored(EntryWindow { path, offset, len }),
            Self::Deflated { offset, len } => RawEntry::Deflated(EntryWindow { path, offset, len }),
        }
    }
}

fn raw_location(
    method: u16,
    encrypted: bool,
    len: u64,
    offset: u64,
) -> Result<RawEntryLocation, ZipError> {
    if encrypted {
        return Err(ZipError::Unsupported);
    }
    match method {
        METHOD_STORE => Ok(RawEntryLocation::Stored { offset, len }),
        METHOD_DEFLATE => Ok(RawEntryLocation::Deflated { offset, len }),
        _ => Err(ZipError::Unsupported),
    }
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
    index_binaries: bool,
) -> Result<(Vec<Entry>, Vec<BinEntry>), ZipError> {
    let mut entries = Vec::new();
    let mut index = Vec::new();
    // The EOCD already gives a strict upper bound. One exact allocation avoids
    // Vec's 2,048 -> 4,096 growth peak (24 KiB + 48 KiB live together),
    // which can truncate a large index when a low-heap image backfill reopens
    // the archive. Failure remains best-effort through the per-entry reserves.
    if index_binaries {
        let _ = index.try_reserve_exact(usize::from(eocd.entry_count).min(MAX_BINARY_INDEX));
    }
    let mut failure = None;
    scan_directory(path, eocd, storage, &mut |name, entry| {
        if is_content(name) {
            if reserve(&mut entries, 1).is_err() {
                failure = Some(ZipError::OutOfMemory);
                return false;
            }
            let mut owned = String::new();
            if owned.try_reserve_exact(name.len()).is_err() {
                failure = Some(ZipError::OutOfMemory);
                return false;
            }
            owned.push_str(name);
            entries.push(Entry {
                name: owned,
                ..entry
            });
        } else if index_binaries && is_decodable_image(name) && index.len() < MAX_BINARY_INDEX {
            // Index growth is best-effort: past the cap (or on OOM) lookups
            // fall back to the directory re-scan.
            if let Some(entry) = binary_entry(name, &entry) {
                if index.try_reserve(1).is_ok() {
                    index.push(entry);
                }
            }
        }
        true
    })
    .await?;
    match failure {
        Some(err) => Err(err),
        None => {
            index.sort_unstable_by_key(|entry| entry.name_hash);
            Ok((entries, index))
        }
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
    let mut failure = None;
    scan_directory(path, eocd, storage, &mut |name, entry| {
        if name == wanted {
            match try_string(name) {
                Ok(owned) => {
                    hit = Some(Entry {
                        name: owned,
                        ..entry
                    })
                }
                Err(error) => failure = Some(error),
            }
            return false; // stop the walk
        }
        true
    })
    .await?;
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(hit)
}

#[cfg(test)]
type ScanStats = usize;
#[cfg(not(test))]
type ScanStats = ();

/// Stream every central-directory record to `visit` (name + located entry, the
/// name only valid for the call) in a rolling buffer — one chunk plus one
/// header resident at a time. `visit` returns `false` to stop early. Records
/// with zip64 sentinels or a non-UTF-8 name are skipped, not surfaced.
async fn scan_directory(
    path: &str,
    eocd: &Eocd,
    storage: &mut (impl AsyncStorage + ?Sized),
    visit: &mut dyn FnMut(&str, Entry) -> bool,
) -> Result<ScanStats, ZipError> {
    let mut buf: Vec<u8> = Vec::new();
    // The directory cap keeps both rolling offsets well within u32.
    let mut head = 0u32;
    let mut dir_read = 0u32; // bytes of the directory pulled from storage
    let mut chunk = alloc_bytes(IN_CHUNK)?;
    #[cfg(test)]
    let mut compactions = 0;

    'directory: for _ in 0..eocd.entry_count {
        // Ensure the fixed header is present.
        if fill(
            path,
            eocd,
            &mut buf,
            &mut head,
            &mut dir_read,
            &mut chunk,
            CDIR_HEADER_LEN,
            storage,
        )
        .await?
        {
            #[cfg(test)]
            {
                compactions += 1;
            }
        }
        let record = buf.get(head as usize..).unwrap_or(&[]);
        if record.len() < CDIR_HEADER_LEN || u32_le(record, 0) != Some(SIG_CDIR) {
            return Err(ZipError::Corrupt);
        }
        let flags = u16_le(record, 8).ok_or(ZipError::Corrupt)?;
        let method = u16_le(record, 10).ok_or(ZipError::Corrupt)?;
        let comp_size = u32_le(record, 20).ok_or(ZipError::Corrupt)?;
        let uncomp_size = u32_le(record, 24).ok_or(ZipError::Corrupt)?;
        let name_len = u16_le(record, 28).ok_or(ZipError::Corrupt)? as usize;
        let extra_len = u16_le(record, 30).ok_or(ZipError::Corrupt)? as usize;
        let comment_len = u16_le(record, 32).ok_or(ZipError::Corrupt)? as usize;
        let local_offset = u32_le(record, 42).ok_or(ZipError::Corrupt)?;
        let total = CDIR_HEADER_LEN + name_len + extra_len + comment_len;

        // Ensure the variable-length remainder (mainly the name) is present.
        if fill(
            path,
            eocd,
            &mut buf,
            &mut head,
            &mut dir_read,
            &mut chunk,
            total,
            storage,
        )
        .await?
        {
            #[cfg(test)]
            {
                compactions += 1;
            }
        }
        let record = buf.get(head as usize..).unwrap_or(&[]);
        if record.len() < total {
            return Err(ZipError::Corrupt);
        }
        let name_bytes = record.get(CDIR_HEADER_LEN..CDIR_HEADER_LEN + name_len);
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
                    break 'directory;
                }
            }
        }
        head += total as u32;
    }
    #[cfg(test)]
    {
        Ok(compactions)
    }
    #[cfg(not(test))]
    {
        Ok(())
    }
}

/// Make at least `need` unread bytes available at `head`, compacting consumed
/// bytes only when a storage refill is required. Returns whether it compacted.
/// A short read before `need` is left for the caller to detect.
#[allow(clippy::too_many_arguments)] // explicit rolling state is clearer than a one-use wrapper
async fn fill(
    path: &str,
    eocd: &Eocd,
    buf: &mut Vec<u8>,
    head: &mut u32,
    dir_read: &mut u32,
    chunk: &mut [u8],
    need: usize,
    storage: &mut (impl AsyncStorage + ?Sized),
) -> Result<bool, ZipError> {
    let mut compacted = false;
    if buf.len().saturating_sub(*head as usize) < need
        && *head > 0
        && u64::from(*dir_read) < eocd.directory_size
    {
        buf.drain(..*head as usize);
        *head = 0;
        compacted = true;
    }
    while buf.len().saturating_sub(*head as usize) < need
        && u64::from(*dir_read) < eocd.directory_size
    {
        let want = (eocd.directory_size - u64::from(*dir_read)).min(chunk.len() as u64) as usize;
        // `want <= chunk.len()`, so this borrows the whole prefix; `.get_mut`
        // keeps it panic-free.
        let Some(dst) = chunk.get_mut(..want) else {
            break;
        };
        let n = storage
            .read_at(path, eocd.directory_offset + u64::from(*dir_read), dst)
            .await?;
        if n == 0 {
            break;
        }
        reserve(buf, n)?;
        buf.extend_from_slice(chunk.get(..n).unwrap_or(&[]));
        *dir_read += n as u32;
    }
    Ok(compacted)
}

/// Entries kept *resident*: the markup and manifest documents plus the
/// stylesheets the decoder reads for class/inline emphasis. Images are
/// deliberately not kept — an image-heavy manifest has thousands of them, and
/// their names alone would exhaust the device heap; [`Archive::raw_entry`]
/// finds them by re-scanning the directory on demand instead. Fonts, JS and
/// the rest are simply never looked up.
fn is_content(name: &str) -> bool {
    const EXTS: &[&str] = &[".xhtml", ".html", ".htm", ".opf", ".xml", ".ncx", ".css"];
    name == "mimetype" || EXTS.iter().any(|ext| ends_with_ci(name, ext))
}

/// Whether a name looks like an image the decode pipeline handles — what the
/// compact binary index covers.
fn is_decodable_image(name: &str) -> bool {
    const EXTS: &[&str] = &[".jpg", ".jpeg", ".png", ".gif"];
    EXTS.iter().any(|ext| ends_with_ci(name, ext))
}

/// Name-verification chunk: ordinary names fit beside the local header in one
/// read; longer hostile names are checked completely in bounded follow-ups.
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
    use crate::test_support::{CountingStorage, MemStorage};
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

    fn image_zip(count: usize) -> (Vec<String>, Vec<u8>) {
        let names: Vec<String> = (0..count)
            .map(|i| std::format!("images/figure-{i:04}.jpg"))
            .collect();
        let entries: Vec<(&str, &[u8])> = names
            .iter()
            .map(|name| (name.as_str(), b"jpeg".as_slice()))
            .collect();
        let zip = build_zip(&entries);
        (names, zip)
    }

    #[test]
    fn binary_index_stays_within_its_device_budget() {
        assert_eq!(core::mem::size_of::<BinEntry>(), 12);
        assert_eq!(
            MAX_BINARY_INDEX * core::mem::size_of::<BinEntry>(),
            48 * 1024
        );
    }

    #[test]
    fn central_scan_compacts_per_chunk_not_entry() {
        let (names, zip) = image_zip(512);
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &zip);
        let eocd = crate::book::drive(find_eocd("/book.epub", zip.len() as u64, &mut storage))
            .expect("end of central directory");
        let mut visited = 0;
        let compactions = crate::book::drive(scan_directory(
            "/book.epub",
            &eocd,
            &mut storage,
            &mut |_, _| {
                visited += 1;
                true
            },
        ))
        .expect("central directory");
        let chunks = eocd.directory_size.div_ceil(IN_CHUNK as u64) as usize;

        assert_eq!(visited, names.len());
        assert!(
            chunks < visited,
            "fixture must pack entries into each chunk"
        );
        assert!(
            compactions <= chunks.saturating_sub(1),
            "{compactions} compactions for {chunks} chunks and {visited} entries"
        );
    }

    #[test]
    fn more_than_2048_images_stay_on_the_indexed_read_budget() {
        let (names, zip) = image_zip(3_259);
        let mut storage = CountingStorage::default();
        storage.inner.seed("/book.epub", &zip);
        let mut archive =
            crate::book::drive(Archive::open("/book.epub", &mut storage)).expect("open");
        storage.take();

        let name = names.last().expect("last image");
        crate::book::drive(archive.raw_entry(name, &mut storage)).expect("indexed image");
        let reads = storage.take();
        assert_eq!(reads.ops, 1, "one verified local-header read: {reads:?}");
        assert_eq!(reads.bytes, (LOCAL_HEADER_LEN + name.len()) as u64);

        crate::book::drive(archive.raw_entry_by_id(name_hash(name), &mut storage))
            .expect("backfill lookup")
            .expect("last image remains indexed");
        let reads = storage.take();
        assert_eq!(reads.ops, 1, "backfill reads one local header: {reads:?}");

        archive.release_large_binary_index();
        assert!(archive.binary_index.is_empty());
    }

    #[test]
    fn overflow_batch_scans_the_directory_once_then_reads_only_headers() {
        let (names, zip) = image_zip(MAX_BINARY_INDEX + 2);
        let mut storage = CountingStorage::default();
        storage.inner.seed("/book.epub", &zip);
        let mut archive =
            crate::book::drive(Archive::open("/book.epub", &mut storage)).expect("open");
        let existing = names[..MAX_BINARY_INDEX]
            .iter()
            .max_by_key(|name| name_hash(name))
            .expect("resident image");
        let overflow = &names[MAX_BINARY_INDEX..];
        let wanted = [
            existing.as_str(),
            overflow[0].as_str(),
            overflow[1].as_str(),
        ];
        storage.take();

        archive
            .prepare_entries(wanted.iter().copied())
            .expect("prepare overflow batch");
        let first = wanted.get(1).expect("first overflow image");
        crate::book::drive(archive.raw_entry(first, &mut storage)).expect("prepared image");
        let scan = storage.take();
        assert_eq!(
            scan.bytes,
            archive.eocd.directory_size + (LOCAL_HEADER_LEN + first.len()) as u64,
            "one complete central-directory walk: {scan:?}"
        );

        crate::book::drive(archive.raw_entry(existing, &mut storage))
            .expect("resident batch image");
        let reads = storage.take();
        assert_eq!(reads.ops, 1, "resident entry was not evicted: {reads:?}");
        assert_eq!(reads.bytes, (LOCAL_HEADER_LEN + existing.len()) as u64);

        let second = wanted.get(2).expect("second overflow image");
        crate::book::drive(archive.raw_entry(second, &mut storage)).expect("prepared image");
        let reads = storage.take();
        assert_eq!(reads.ops, 1, "one header for the second image: {reads:?}");
        assert_eq!(reads.bytes, (LOCAL_HEADER_LEN + second.len()) as u64);
    }

    #[test]
    fn a_full_length_hash_collision_cannot_select_the_wrong_image() {
        let prefix = "p".repeat(MAX_VERIFY_NAME + 8);
        let wanted = std::format!("images/{prefix}-a.jpg");
        let collision = std::format!("images/{prefix}-b.jpg");
        let mut storage = MemStorage::default();
        storage.seed(
            "/book.epub",
            &build_zip(&[(wanted.as_str(), b"right"), (collision.as_str(), b"wrong")]),
        );
        let mut archive =
            crate::book::drive(Archive::open("/book.epub", &mut storage)).expect("open");
        let wanted_hash = name_hash(&wanted);
        let collision_at = archive
            .binary_index
            .iter()
            .position(|entry| entry.name_hash == name_hash(&collision))
            .expect("collision entry");
        let wanted_at = archive
            .binary_index
            .iter()
            .position(|entry| entry.name_hash == wanted_hash)
            .expect("wanted entry");
        archive.binary_index[collision_at].name_hash = wanted_hash;
        archive.binary_index[wanted_at].name_hash = wanted_hash.wrapping_add(1);
        archive
            .binary_index
            .sort_unstable_by_key(|entry| entry.name_hash);

        let RawEntry::Stored(window) =
            crate::book::drive(archive.raw_entry(&wanted, &mut storage)).expect("wanted image")
        else {
            panic!("the first fixture entry is stored")
        };
        let mut bytes = [0; 5];
        Storage::read_at(&mut storage, &window.path, window.offset, &mut bytes)
            .expect("image bytes");
        assert_eq!(&bytes, b"right");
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
        let mut archive =
            crate::book::drive(Archive::open_unindexed("/book.epub", &mut storage)).expect("open");
        assert!(archive.binary_index.is_empty());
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
        let mut archive =
            crate::book::drive(Archive::open("/book.epub", &mut storage)).expect("open");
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

    #[test]
    fn entry_name_allocation_failure_is_recoverable() {
        let name = "OPS/long-content-name.xhtml";
        let layout = core::alloc::Layout::array::<u8>(name.len()).expect("name layout");
        let (owned, refused) =
            crate::book::epub::tests::with_refused_layout(layout, || try_string(name));

        assert!(refused, "test allocator did not see the entry-name layout");
        assert_eq!(owned, Err(ZipError::OutOfMemory));
    }
}
