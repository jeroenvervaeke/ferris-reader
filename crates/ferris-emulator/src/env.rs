//! The emulator's decode env: shared ownership of the storage medium plus
//! the inflate pool, thread-safe (`Arc<Mutex>`) because the interactive
//! front-end drives the emulator from several host threads. Machines clone
//! it into their futures; the harness uses the same handle for its sync
//! storage calls, so everything sees one store. Locking is per-op and
//! uncontended in tests — always-ready, keeping the harness deterministic.

use std::boxed::Box;
use std::sync::{Arc, Mutex, MutexGuard};

use ferris_core::book::{DecodeEnv, DecodeGuard, InflatePool};
use ferris_hal::{DirEntry, Storage, StorageError};

type Inner = (Box<dyn Storage + Send>, InflatePool);

/// Cloneable shared handle over the emulator's storage + pool.
pub struct HostEnv {
    inner: Arc<Mutex<Inner>>,
}

impl Clone for HostEnv {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl HostEnv {
    pub fn new(storage: Box<dyn Storage + Send>) -> Self {
        // Storage internals (host fs handles, the in-memory card's map) are
        // host modelling with no device-heap equivalent — the firmware's SD
        // layer is static `heapless` state — so every call through the medium
        // runs devheap-exempt. The wrapper is inert without an armed arena.
        let storage: Box<dyn Storage + Send> = Box::new(ExemptStorage(storage));
        Self {
            inner: Arc::new(Mutex::new((storage, InflatePool::new()))),
        }
    }

    /// Run `f` with the storage and pool — the harness-side sync access.
    pub fn with_sync<T>(&self, f: impl FnOnce(&mut dyn Storage, &mut InflatePool) -> T) -> T {
        let mut guard = lock(&self.inner);
        let (storage, pool) = &mut *guard;
        f(&mut **storage, pool)
    }
}

/// One held env: the storage and pool, borrowed together.
pub struct HostGuard<'a> {
    guard: MutexGuard<'a, Inner>,
}

impl DecodeGuard for HostGuard<'_> {
    type Stor = Box<dyn Storage + Send>;

    fn parts(&mut self) -> (&mut Self::Stor, &mut InflatePool) {
        let (storage, pool) = &mut *self.guard;
        (storage, pool)
    }

    fn sync_parts(&mut self) -> (&mut dyn Storage, &mut InflatePool) {
        let (storage, pool) = &mut *self.guard;
        (&mut **storage, pool)
    }
}

impl DecodeEnv for HostEnv {
    type Stor = Box<dyn Storage + Send>;
    type Guard<'a> = HostGuard<'a>;

    async fn lock(&self) -> HostGuard<'_> {
        HostGuard {
            guard: lock(&self.inner),
        }
    }
}

/// The harness side: plain sync [`Storage`], locking per op.
impl Storage for HostEnv {
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        lock(&self.inner).0.read_dir(path, visit)
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        lock(&self.inner).0.read_file(path, buf)
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        lock(&self.inner).0.read_at(path, offset, buf)
    }

    fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        lock(&self.inner).0.len(path)
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        lock(&self.inner).0.write_file(path, bytes)
    }

    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        lock(&self.inner).0.append_file(path, bytes)
    }

    fn write_at(&mut self, path: &str, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        lock(&self.inner).0.write_at(path, offset, bytes)
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        lock(&self.inner).0.create_dir(path)
    }

    fn remove_file(&mut self, path: &str) -> Result<(), StorageError> {
        lock(&self.inner).0.remove_file(path)
    }

    fn exists(&mut self, path: &str) -> bool {
        lock(&self.inner).0.exists(path)
    }
}

/// Runs every [`Storage`] call outside the device-heap scope (see
/// [`HostEnv::new`]): the medium's own allocations model the SD card and the
/// host filesystem, not the device heap. Buffers the *app* hands in were
/// already routed when the app allocated them, so filling them here is
/// unaffected.
struct ExemptStorage(Box<dyn Storage + Send>);

impl Storage for ExemptStorage {
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        ferris_devheap::exempt(|| self.0.read_dir(path, visit))
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        ferris_devheap::exempt(|| self.0.read_file(path, buf))
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        ferris_devheap::exempt(|| self.0.read_at(path, offset, buf))
    }

    fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        ferris_devheap::exempt(|| self.0.len(path))
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        ferris_devheap::exempt(|| self.0.write_file(path, bytes))
    }

    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        ferris_devheap::exempt(|| self.0.append_file(path, bytes))
    }

    fn write_at(&mut self, path: &str, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        ferris_devheap::exempt(|| self.0.write_at(path, offset, bytes))
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        ferris_devheap::exempt(|| self.0.create_dir(path))
    }

    fn remove_file(&mut self, path: &str) -> Result<(), StorageError> {
        ferris_devheap::exempt(|| self.0.remove_file(path))
    }

    fn exists(&mut self, path: &str) -> bool {
        ferris_devheap::exempt(|| self.0.exists(path))
    }
}

/// Uncontended in practice (single-threaded tests; the interactive threads
/// serialize on the outer emulator mutex). A poisoned lock only means a
/// panicking test thread — propagate the inner state anyway.
fn lock(inner: &Arc<Mutex<Inner>>) -> MutexGuard<'_, Inner> {
    match inner.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
