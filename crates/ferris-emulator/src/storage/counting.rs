//! Deterministic storage accounting for host-side performance tests.
//!
//! Wall-clock benchmarks against [`MemoryStorage`](super::MemoryStorage) hide
//! the cost that dominates on the X3: every SD path walk and transfer has a
//! fixed latency. [`CountingStorage`] wraps any host [`Storage`] and records
//! calls, bytes, directory entries, and a configurable latency total without
//! sleeping. Tests can therefore pin I/O shape without becoming timing-flaky,
//! while Criterion can report the modelled device time separately from host
//! CPU time.

use std::sync::{Arc, Mutex, MutexGuard};

use ferris_hal::{DirEntry, Storage, StorageError};

/// Fixed-latency SD model used by [`CountingStorage`].
///
/// Transfers are charged once per operation plus once per started 512-byte
/// block. Metadata calls and directory entries have separate costs so an
/// accidental path-probe or archive scan is visible even when it moves no
/// payload bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatencyModel {
    pub read_call_us: u64,
    pub read_block_us: u64,
    pub write_call_us: u64,
    pub write_block_us: u64,
    pub metadata_call_us: u64,
    pub directory_entry_us: u64,
}

impl LatencyModel {
    /// A conservative X3 SD-card model. These are deliberately round reference
    /// values, not a claim about one card; hardware runs provide the real
    /// timings, while this model makes changes in I/O shape deterministic.
    pub const X3_SD: Self = Self {
        read_call_us: 1_000,
        read_block_us: 250,
        write_call_us: 2_000,
        write_block_us: 1_000,
        metadata_call_us: 2_000,
        directory_entry_us: 100,
    };

    const fn blocks(bytes: usize) -> u64 {
        (bytes as u64).div_ceil(512)
    }

    const fn read_us(self, bytes: usize) -> u64 {
        self.read_call_us + Self::blocks(bytes) * self.read_block_us
    }

    const fn write_us(self, bytes: usize) -> u64 {
        self.write_call_us + Self::blocks(bytes) * self.write_block_us
    }
}

impl Default for LatencyModel {
    fn default() -> Self {
        Self::X3_SD
    }
}

/// One snapshot of storage work since the last reset.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StorageMetrics {
    pub read_dir_calls: u64,
    pub directory_entries: u64,
    pub read_file_calls: u64,
    pub read_file_bytes: u64,
    pub read_at_calls: u64,
    pub read_at_bytes: u64,
    pub len_calls: u64,
    pub write_file_calls: u64,
    pub write_file_bytes: u64,
    pub append_file_calls: u64,
    pub append_file_bytes: u64,
    pub create_dir_calls: u64,
    pub remove_file_calls: u64,
    pub exists_calls: u64,
    pub read_us: u64,
    pub write_us: u64,
    pub metadata_us: u64,
}

impl StorageMetrics {
    #[must_use]
    pub const fn total_calls(self) -> u64 {
        self.read_dir_calls
            + self.read_file_calls
            + self.read_at_calls
            + self.len_calls
            + self.write_file_calls
            + self.append_file_calls
            + self.create_dir_calls
            + self.remove_file_calls
            + self.exists_calls
    }

    #[must_use]
    pub const fn total_us(self) -> u64 {
        self.read_us + self.write_us + self.metadata_us
    }
}

/// Cloneable observation handle retained after the wrapped store is moved into
/// an [`Emulator`](crate::Emulator).
#[derive(Debug, Clone, Default)]
pub struct StorageProbe {
    metrics: Arc<Mutex<StorageMetrics>>,
}

impl StorageProbe {
    #[must_use]
    pub fn snapshot(&self) -> StorageMetrics {
        *lock(&self.metrics)
    }

    pub fn reset(&self) {
        *lock(&self.metrics) = StorageMetrics::default();
    }
}

/// A transparent [`Storage`] wrapper that records deterministic I/O metrics.
pub struct CountingStorage<S> {
    inner: S,
    probe: StorageProbe,
    latency: LatencyModel,
}

impl<S> CountingStorage<S> {
    #[must_use]
    pub fn new(inner: S, latency: LatencyModel) -> Self {
        Self {
            inner,
            probe: StorageProbe::default(),
            latency,
        }
    }

    #[must_use]
    pub fn probe(&self) -> StorageProbe {
        self.probe.clone()
    }

    #[must_use]
    pub fn into_inner(self) -> S {
        self.inner
    }

    fn record(&self, f: impl FnOnce(&mut StorageMetrics)) {
        f(&mut lock(&self.probe.metrics));
    }
}

impl<S: Storage> Storage for CountingStorage<S> {
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        let mut entries = 0u64;
        let result = self.inner.read_dir(path, &mut |entry| {
            entries = entries.saturating_add(1);
            visit(entry);
        });
        let latency = self.latency;
        self.record(|m| {
            m.read_dir_calls += 1;
            m.directory_entries = m.directory_entries.saturating_add(entries);
            m.metadata_us = m
                .metadata_us
                .saturating_add(latency.metadata_call_us)
                .saturating_add(entries.saturating_mul(latency.directory_entry_us));
        });
        result
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        let result = self.inner.read_file(path, buf);
        let bytes = result.as_ref().copied().unwrap_or(0);
        let latency = self.latency;
        self.record(|m| {
            m.read_file_calls += 1;
            m.read_file_bytes = m.read_file_bytes.saturating_add(bytes as u64);
            m.read_us = m.read_us.saturating_add(latency.read_us(bytes));
        });
        result
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        let result = self.inner.read_at(path, offset, buf);
        let bytes = result.as_ref().copied().unwrap_or(0);
        let latency = self.latency;
        self.record(|m| {
            m.read_at_calls += 1;
            m.read_at_bytes = m.read_at_bytes.saturating_add(bytes as u64);
            m.read_us = m.read_us.saturating_add(latency.read_us(bytes));
        });
        result
    }

    fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        let result = self.inner.len(path);
        let latency = self.latency;
        self.record(|m| {
            m.len_calls += 1;
            m.metadata_us = m.metadata_us.saturating_add(latency.metadata_call_us);
        });
        result
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let result = self.inner.write_file(path, bytes);
        let transferred = usize::from(result.is_ok()) * bytes.len();
        let latency = self.latency;
        self.record(|m| {
            m.write_file_calls += 1;
            m.write_file_bytes = m.write_file_bytes.saturating_add(transferred as u64);
            m.write_us = m.write_us.saturating_add(latency.write_us(transferred));
        });
        result
    }

    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let result = self.inner.append_file(path, bytes);
        let transferred = usize::from(result.is_ok()) * bytes.len();
        let latency = self.latency;
        self.record(|m| {
            m.append_file_calls += 1;
            m.append_file_bytes = m.append_file_bytes.saturating_add(transferred as u64);
            m.write_us = m.write_us.saturating_add(latency.write_us(transferred));
        });
        result
    }

    fn write_at(&mut self, path: &str, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        let result = self.inner.write_at(path, offset, bytes);
        let transferred = usize::from(result.is_ok()) * bytes.len();
        let latency = self.latency;
        self.record(|m| {
            m.write_file_calls += 1;
            m.write_file_bytes = m.write_file_bytes.saturating_add(transferred as u64);
            m.write_us = m.write_us.saturating_add(latency.write_us(transferred));
        });
        result
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        let result = self.inner.create_dir(path);
        let latency = self.latency;
        self.record(|m| {
            m.create_dir_calls += 1;
            m.metadata_us = m.metadata_us.saturating_add(latency.metadata_call_us);
        });
        result
    }

    fn remove_file(&mut self, path: &str) -> Result<(), StorageError> {
        let result = self.inner.remove_file(path);
        let latency = self.latency;
        self.record(|m| {
            m.remove_file_calls += 1;
            m.metadata_us = m.metadata_us.saturating_add(latency.metadata_call_us);
        });
        result
    }

    fn exists(&mut self, path: &str) -> bool {
        let result = self.inner.exists(path);
        let latency = self.latency;
        self.record(|m| {
            m.exists_calls += 1;
            m.metadata_us = m.metadata_us.saturating_add(latency.metadata_call_us);
        });
        result
    }
}

fn lock(metrics: &Arc<Mutex<StorageMetrics>>) -> MutexGuard<'_, StorageMetrics> {
    match metrics.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryStorage;

    #[test]
    fn counts_calls_bytes_scans_and_modelled_latency() {
        let store = MemoryStorage::new();
        store.seed("/books/a.epub", b"abcdef");
        store.seed("/books/sub/b.epub", b"book");
        let mut store = CountingStorage::new(store, LatencyModel::X3_SD);
        let probe = store.probe();

        let mut names = Vec::new();
        store
            .read_dir("/books", &mut |e| names.push(e.name.to_string()))
            .unwrap();
        let mut buf = [0; 4];
        assert_eq!(store.read_at("/books/a.epub", 1, &mut buf), Ok(4));
        assert_eq!(store.write_file("/state", b"123"), Ok(()));
        assert!(store.exists("/state"));

        let metrics = probe.snapshot();
        assert_eq!(names.len(), 2);
        assert_eq!(metrics.read_dir_calls, 1);
        assert_eq!(metrics.directory_entries, 2);
        assert_eq!(metrics.read_at_calls, 1);
        assert_eq!(metrics.read_at_bytes, 4);
        assert_eq!(metrics.write_file_calls, 1);
        assert_eq!(metrics.write_file_bytes, 3);
        assert_eq!(metrics.exists_calls, 1);
        assert_eq!(metrics.total_calls(), 4);
        assert_eq!(metrics.read_us, 1_250);
        assert_eq!(metrics.write_us, 3_000);
        assert_eq!(metrics.metadata_us, 4_200);
        assert_eq!(metrics.total_us(), 8_450);

        probe.reset();
        assert_eq!(probe.snapshot(), StorageMetrics::default());
    }
}
