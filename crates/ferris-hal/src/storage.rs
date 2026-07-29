//! The file-storage boundary: the [`Storage`] trait, its entry/error types,
//! and the settings-blob size bound shells and the schema share.

/// Errors reported by a [`Storage`] backend. Coarse on purpose: the UI can
/// only tell the user "no card" or "that failed", so finer distinctions
/// would be dead weight (backends log their own details).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageError {
    /// The medium is not there: no SD card inserted / mount failed / the
    /// emulator's root directory is missing.
    NotAvailable,
    /// The path does not exist.
    NotFound,
    /// Any other backend failure (transport error, filesystem corruption,
    /// out of space).
    Io,
}

/// One entry yielded by [`Storage::read_dir`]. The name borrows from the
/// backend's iteration state, so listing a directory allocates nothing in
/// the trait — the caller decides what to keep.
#[derive(Debug, Clone, Copy)]
pub struct DirEntry<'a> {
    /// Base name (no path, no trailing slash).
    pub name: &'a str,
    pub is_dir: bool,
    /// File size in bytes; `0` for directories. Carried on the entry the
    /// single scan already yields, so a listing reports sizes without a
    /// second stat walk per file.
    pub size: u64,
}

/// The user-visible file store: the SD card on device, a host directory in
/// the emulator.
///
/// Paths are absolute, `/`-separated, rooted at the medium ("/" is the SD
/// root); no trailing slashes. This is where books live and where all
/// ferris state files (settings, recent books — the `/ferris` layout) are
/// kept, so user data survives reflashing the firmware and travels with the
/// card.
///
/// Sync on purpose: individual
/// operations are milliseconds-scale, and the input task keeps queueing
/// events while the app loop blocks. [`read_at`](Storage::read_at) is the
/// streaming (seek-and-read) primitive the reader engine pages books through.
pub trait Storage {
    /// Visit every entry of the directory at `path`, in backend order
    /// (callers sort). The callback borrows each name only for the duration
    /// of the call.
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError>;

    /// Read the file at `path` into `buf`, returning how many bytes were
    /// read. A file longer than `buf` is truncated to `buf.len()` — callers
    /// reading self-validating blobs size `buf` for their schema.
    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError>;

    /// Read up to `buf.len()` bytes from `path` starting at byte `offset`.
    /// Returns the number of bytes read; a value `< buf.len()` means the end
    /// of the file was reached (0 when `offset` is at or past the end). This
    /// is the streaming read the reader engine pages a book through without
    /// ever holding it whole in RAM.
    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError>;

    /// The size of the file at `path`, in bytes. The EPUB engine needs this to
    /// locate a zip's end-of-central-directory record (anchored at the file's
    /// tail), which `read_at`'s clamp-to-EOF semantics hide — a streaming read
    /// alone can't find the size without walking the whole file.
    ///
    /// Must succeed for any readable path **even while other operations hold
    /// handles on it** (e.g. an implementation's cached `read_at` handle) —
    /// callers interleave `len` with streaming reads of the same file, and an
    /// "already open" error surfacing as 0 silently corrupts the section
    /// offset tables built on top of it.
    fn len(&mut self, path: &str) -> Result<u64, StorageError>;

    /// Create or replace the file at `path` with exactly `bytes`.
    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError>;

    /// Append `bytes` to the end of the file at `path`, creating it if absent.
    /// Lets the EPUB engine build its block cache in bounded chunks so a whole
    /// decoded book never has to sit in RAM at once.
    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError>;

    /// Write `bytes` at `offset`, preserving the rest of the file and extending
    /// it when needed. Backends that do not support seekable writes may keep the
    /// default error; disk-backed image decoders then fall back to `alt` text.
    fn write_at(&mut self, _path: &str, _offset: u64, _bytes: &[u8]) -> Result<(), StorageError> {
        Err(StorageError::Io)
    }

    /// Create the directory at `path`; succeeds if it already exists.
    /// (Parents must exist — nothing currently needs recursive creation.)
    fn create_dir(&mut self, path: &str) -> Result<(), StorageError>;

    /// Remove the regular file at `path`. Reports [`StorageError::NotFound`]
    /// when nothing is there and **refuses directories** — a directory path is
    /// a [`StorageError::Io`] error, not a silent success, so a stray `rm`
    /// can't wipe a subtree (callers meaning to drop a directory need a
    /// separate primitive). Like every mutating op, a backend that keeps a
    /// sticky read handle on `path` must drop it first, or a later read reuses
    /// a freed cluster chain.
    fn remove_file(&mut self, path: &str) -> Result<(), StorageError>;

    /// True if a file or directory exists at `path`. Backends that cannot
    /// tell (no card) report false, so callers that must distinguish missing
    /// from unavailable storage use [`Storage::len`] instead.
    fn exists(&mut self, path: &str) -> bool;
}

/// The **async** file-storage boundary the decode pipeline runs on (#41).
/// Same contract as [`Storage`], op for op — but every method is awaitable,
/// so a shell whose backend is truly asynchronous (the firmware's DMA-backed
/// SD stack) can run other tasks while a transfer is in flight, instead of
/// blocking the executor for the whole op.
///
/// Only the decode pipeline (the background build machinery) speaks this
/// trait; the UI/event paths stay on the sync [`Storage`]. Every sync
/// backend gets this trait for free through the blanket impl below — its
/// futures are always immediately ready, which is exactly what keeps the
/// emulator deterministic (a `StepMachine` poll still completes one whole
/// bounded slice; nothing ever suspends mid-op on the host).
///
/// Not dyn-compatible (async methods): pipeline code is generic over it.
/// Deliberately **not** `Send`-bounded: the firmware runs one thread-mode
/// executor (embassy `spawn` needs no `Send`) and host tests own their app
/// per test thread — a `Send` bound here would also break the blanket impl
/// for `dyn Storage` callers below.
#[allow(async_fn_in_trait)]
pub trait AsyncStorage {
    async fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError>;
    async fn read_at(
        &mut self,
        path: &str,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, StorageError>;
    async fn len(&mut self, path: &str) -> Result<u64, StorageError>;
    async fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError>;
    async fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError>;
    async fn create_dir(&mut self, path: &str) -> Result<(), StorageError>;
    async fn exists(&mut self, path: &str) -> bool;
}

/// Every sync backend is a valid async backend whose ops complete
/// immediately — the emulator's `MemStorage`, the tests' fault-injection
/// wrappers, `&mut dyn Storage` call sites, and any shell that has not gone
/// async yet.
impl<S: Storage + ?Sized> AsyncStorage for S {
    async fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        Storage::read_file(self, path, buf)
    }

    async fn read_at(
        &mut self,
        path: &str,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, StorageError> {
        Storage::read_at(self, path, offset, buf)
    }

    async fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        Storage::len(self, path)
    }

    async fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        Storage::write_file(self, path, bytes)
    }

    async fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        Storage::append_file(self, path, bytes)
    }

    async fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        Storage::create_dir(self, path)
    }

    async fn exists(&mut self, path: &str) -> bool {
        Storage::exists(self, path)
    }
}

/// Boxed storages forward — what lets a shell keep `Box<dyn Storage>` while
/// wrapping it in the host decode env.
impl<T: Storage + ?Sized> Storage for alloc::boxed::Box<T> {
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        (**self).read_dir(path, visit)
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        (**self).read_file(path, buf)
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        (**self).read_at(path, offset, buf)
    }

    fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        (**self).len(path)
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        (**self).write_file(path, bytes)
    }

    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        (**self).append_file(path, bytes)
    }

    fn write_at(&mut self, path: &str, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        (**self).write_at(path, offset, bytes)
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        (**self).create_dir(path)
    }

    fn remove_file(&mut self, path: &str) -> Result<(), StorageError> {
        (**self).remove_file(path)
    }

    fn exists(&mut self, path: &str) -> bool {
        (**self).exists(path)
    }
}

/// Upper bound on the settings blob size, shared by shells (buffer sizing)
/// and the schema (encode capacity). Generous: the blob is currently well
/// under 16 bytes.
pub const SETTINGS_MAX_BYTES: usize = 64;
