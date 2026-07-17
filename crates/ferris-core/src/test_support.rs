//! Test doubles shared by the crate's unit tests.

extern crate std;

use std::collections::{BTreeMap, BTreeSet};
use std::string::{String, ToString};
use std::vec::Vec;

use ferris_hal::{DirEntry, Storage, StorageError};

/// Minimal in-memory `Storage` for schema/migration/recents tests.
/// Directories are implied by file paths plus any explicitly created ones;
/// `broken` models a missing card (every operation fails).
#[derive(Default)]
pub struct MemStorage {
    pub files: BTreeMap<String, Vec<u8>>,
    pub dirs: BTreeSet<String>,
    pub broken: bool,
}

impl MemStorage {
    /// Convenience seeding: `write_file` without the `Result` noise.
    pub fn seed(&mut self, path: &str, bytes: &[u8]) {
        self.files.insert(path.to_string(), bytes.to_vec());
    }
}

impl Storage for MemStorage {
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        if self.broken {
            return Err(StorageError::NotAvailable);
        }
        let prefix = if path == "/" {
            "/".to_string()
        } else {
            std::format!("{path}/")
        };
        // Files directly in `path`, plus first components of deeper paths
        // (implied directories) and explicitly created child dirs.
        let mut seen_dirs = BTreeSet::new();
        for name in self.files.keys() {
            if let Some(rest) = name.strip_prefix(&prefix) {
                match rest.split_once('/') {
                    None => visit(DirEntry {
                        name: rest,
                        is_dir: false,
                    }),
                    Some((dir, _)) => {
                        seen_dirs.insert(dir.to_string());
                    }
                }
            }
        }
        for name in self.dirs.iter() {
            if let Some(rest) = name.strip_prefix(&prefix) {
                if !rest.contains('/') {
                    seen_dirs.insert(rest.to_string());
                }
            }
        }
        for dir in &seen_dirs {
            visit(DirEntry {
                name: dir,
                is_dir: true,
            });
        }
        Ok(())
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        if self.broken {
            return Err(StorageError::NotAvailable);
        }
        let bytes = self.files.get(path).ok_or(StorageError::NotFound)?;
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        if self.broken {
            return Err(StorageError::NotAvailable);
        }
        let bytes = self.files.get(path).ok_or(StorageError::NotFound)?;
        let start = (offset as usize).min(bytes.len());
        let n = (bytes.len() - start).min(buf.len());
        buf[..n].copy_from_slice(&bytes[start..start + n]);
        Ok(n)
    }

    fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        if self.broken {
            return Err(StorageError::NotAvailable);
        }
        let bytes = self.files.get(path).ok_or(StorageError::NotFound)?;
        Ok(bytes.len() as u64)
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        if self.broken {
            return Err(StorageError::NotAvailable);
        }
        self.files.insert(path.to_string(), bytes.to_vec());
        Ok(())
    }

    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        if self.broken {
            return Err(StorageError::NotAvailable);
        }
        self.files
            .entry(path.to_string())
            .or_default()
            .extend_from_slice(bytes);
        Ok(())
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        if self.broken {
            return Err(StorageError::NotAvailable);
        }
        self.dirs.insert(path.to_string());
        Ok(())
    }

    fn exists(&mut self, path: &str) -> bool {
        !self.broken && (self.files.contains_key(path) || self.dirs.contains(path))
    }
}

/// Storage-operation counters for asserting I/O *budgets* — the host-side
/// proxy for device SD time that [`MemStorage`]'s O(1) ops make invisible.
/// On the device every operation costs real milliseconds (directory scans,
/// cluster walks), so a regression that multiplies op counts multiplies
/// background-step latency — exactly the class of bug budget tests pin down.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StorageOps {
    /// Total operations (any kind).
    pub ops: u64,
    /// Operations that open a file by path (`read_file`, `len`, `write_file`,
    /// `append_file`) — the expensive kind on FAT (a directory scan each).
    pub opens: u64,
    /// Bytes moved in either direction.
    pub bytes: u64,
}

impl StorageOps {
    fn count(&mut self, opens: u64, bytes: usize) {
        self.ops += 1;
        self.opens += opens;
        self.bytes += bytes as u64;
    }
}

/// A [`MemStorage`] that counts every operation, for I/O-budget assertions.
#[derive(Default)]
pub struct CountingStorage {
    pub inner: MemStorage,
    pub counts: StorageOps,
}

impl CountingStorage {
    /// Counters since the last call, resetting them.
    pub fn take(&mut self) -> StorageOps {
        core::mem::take(&mut self.counts)
    }
}

impl Storage for CountingStorage {
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        self.counts.count(1, 0);
        self.inner.read_dir(path, visit)
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        let n = self.inner.read_file(path, buf);
        self.counts.count(1, n.as_ref().copied().unwrap_or(0));
        n
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        let n = self.inner.read_at(path, offset, buf);
        // Sticky handles make repeated same-file `read_at` cheap on device, so
        // it counts as an op, not an open.
        self.counts.count(0, n.as_ref().copied().unwrap_or(0));
        n
    }

    fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        self.counts.count(1, 0);
        self.inner.len(path)
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.counts.count(1, bytes.len());
        self.inner.write_file(path, bytes)
    }

    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.counts.count(1, bytes.len());
        self.inner.append_file(path, bytes)
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        self.counts.count(1, 0);
        self.inner.create_dir(path)
    }

    fn exists(&mut self, path: &str) -> bool {
        self.counts.count(1, 0);
        self.inner.exists(path)
    }
}
