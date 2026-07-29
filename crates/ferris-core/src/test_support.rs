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
    pub fail_next_read: Option<StorageError>,
    pub fail_read_at_after: Option<usize>,
    pub fail_next_len: Option<StorageError>,
    pub fail_next_write: Option<StorageError>,
    pub reject_extending_write_at: bool,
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
        for (name, bytes) in &self.files {
            if let Some(rest) = name.strip_prefix(&prefix) {
                match rest.split_once('/') {
                    None => visit(DirEntry {
                        name: rest,
                        is_dir: false,
                        size: bytes.len() as u64,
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
                size: 0,
            });
        }
        Ok(())
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        if let Some(error) = self.fail_next_read.take() {
            return Err(error);
        }
        if self.broken {
            return Err(StorageError::NotAvailable);
        }
        let bytes = self.files.get(path).ok_or(StorageError::NotFound)?;
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        if self.fail_read_at_after == Some(0) {
            self.fail_read_at_after = None;
            return Err(StorageError::Io);
        }
        if let Some(remaining) = &mut self.fail_read_at_after {
            *remaining -= 1;
        }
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
        if let Some(error) = self.fail_next_len.take() {
            return Err(error);
        }
        if self.broken {
            return Err(StorageError::NotAvailable);
        }
        let bytes = self.files.get(path).ok_or(StorageError::NotFound)?;
        Ok(bytes.len() as u64)
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        if let Some(error) = self.fail_next_write.take() {
            return Err(error);
        }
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

    fn write_at(&mut self, path: &str, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        if self.broken {
            return Err(StorageError::NotAvailable);
        }
        let offset = usize::try_from(offset).map_err(|_| StorageError::Io)?;
        let end = offset.checked_add(bytes.len()).ok_or(StorageError::Io)?;
        let file = self.files.entry(path.to_string()).or_default();
        if self.reject_extending_write_at && end > file.len() {
            return Err(StorageError::Io);
        }
        file.resize(file.len().max(end), 0);
        file[offset..end].copy_from_slice(bytes);
        Ok(())
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        if self.broken {
            return Err(StorageError::NotAvailable);
        }
        self.dirs.insert(path.to_string());
        Ok(())
    }

    fn remove_file(&mut self, path: &str) -> Result<(), StorageError> {
        if self.broken {
            return Err(StorageError::NotAvailable);
        }
        if self.files.remove(path).is_some() {
            Ok(())
        } else if self.dirs.contains(path) {
            Err(StorageError::Io)
        } else {
            Err(StorageError::NotFound)
        }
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
    /// Operations that open a file by path — the expensive kind on FAT. The
    /// firmware's closed append context makes repeated same-file appends zero.
    pub opens: u64,
    /// Calls to `append_file`, warm or cold.
    pub append_calls: u64,
    /// Appends that missed the firmware-style closed context and walked a path.
    pub append_opens: u64,
    /// Completeness probes of `.fim` paths (`read_file`/`len`). A cold image
    /// manifest makes this zero regardless of the number of missing images.
    pub fim_probes: u64,
    /// Bytes moved in either direction.
    pub bytes: u64,
    /// Directory entries walked resolving paths — the FAT scan-cost model:
    /// each component of an opened path is found by scanning its parent
    /// directory end to end, so an op's cost is the sum of the entry counts
    /// of every directory on the way. `opens` says how many scans happened;
    /// this says how long they were (a 600-entry cache dir vs a 4-entry
    /// bucket is the same `opens` but ~150× the device time).
    pub scanned: u64,
}

impl StorageOps {
    fn count(&mut self, opens: u64, scanned: u64, bytes: usize) {
        self.ops += 1;
        self.opens += opens;
        self.scanned += scanned;
        self.bytes += bytes as u64;
    }
}

/// A [`MemStorage`] that counts every operation, for I/O-budget assertions.
#[derive(Default)]
pub struct CountingStorage {
    pub inner: MemStorage,
    pub counts: StorageOps,
    append_path: Option<String>,
}

impl CountingStorage {
    /// Counters since the last call, resetting them.
    pub fn take(&mut self) -> StorageOps {
        core::mem::take(&mut self.counts)
    }

    /// The scan-cost of resolving `path`: the entry count of every directory
    /// walked to reach it (see [`StorageOps::scanned`]). Charged for the ops
    /// that open by path; `read_at` stays exempt like its `opens` charge —
    /// the device's sticky handles skip the walk on repeated reads.
    fn scan_cost(&mut self, path: &str) -> u64 {
        let mut cost = dir_entries(&mut self.inner, "/");
        // Every '/' past the leading one ends a parent-directory prefix.
        for (i, _) in path.match_indices('/').skip(1) {
            cost += dir_entries(&mut self.inner, &path[..i]);
        }
        cost
    }
}

fn dir_entries(inner: &mut MemStorage, dir: &str) -> u64 {
    let mut n = 0;
    let _ = inner.read_dir(dir, &mut |_| n += 1);
    n
}

impl Storage for CountingStorage {
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        let scanned = self.scan_cost(path);
        self.counts.count(1, scanned, 0);
        self.inner.read_dir(path, visit)
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        let scanned = self.scan_cost(path);
        let n = self.inner.read_file(path, buf);
        self.counts
            .count(1, scanned, n.as_ref().copied().unwrap_or(0));
        self.counts.fim_probes += u64::from(path.ends_with(".fim"));
        n
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        let n = self.inner.read_at(path, offset, buf);
        // Sticky handles make repeated same-file `read_at` cheap on device, so
        // it counts as an op, not an open (and scans nothing).
        self.counts.count(0, 0, n.as_ref().copied().unwrap_or(0));
        n
    }

    fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        let scanned = self.scan_cost(path);
        self.counts.count(1, scanned, 0);
        self.counts.fim_probes += u64::from(path.ends_with(".fim"));
        self.inner.len(path)
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let scanned = self.scan_cost(path);
        self.counts.count(1, scanned, bytes.len());
        let result = self.inner.write_file(path, bytes);
        self.append_path = result.is_ok().then(|| path.to_string());
        result
    }

    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let opens = u64::from(self.append_path.as_deref() != Some(path));
        let scanned = if opens == 0 { 0 } else { self.scan_cost(path) };
        let result = self.inner.append_file(path, bytes);
        self.counts.count(opens, scanned, bytes.len());
        self.counts.append_calls += 1;
        self.counts.append_opens += opens;
        self.append_path = result.is_ok().then(|| path.to_string());
        result
    }

    fn write_at(&mut self, path: &str, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        let opens = u64::from(self.append_path.as_deref() != Some(path));
        let scanned = if opens == 0 { 0 } else { self.scan_cost(path) };
        let result = self.inner.write_at(path, offset, bytes);
        self.counts.count(opens, scanned, bytes.len());
        self.append_path = result.is_ok().then(|| path.to_string());
        result
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        let scanned = self.scan_cost(path);
        self.counts.count(1, scanned, 0);
        self.inner.create_dir(path)
    }

    fn remove_file(&mut self, path: &str) -> Result<(), StorageError> {
        let scanned = self.scan_cost(path);
        self.counts.count(1, scanned, 0);
        if self.append_path.as_deref() == Some(path) {
            self.append_path = None;
        }
        self.inner.remove_file(path)
    }

    fn exists(&mut self, path: &str) -> bool {
        let scanned = self.scan_cost(path);
        self.counts.count(1, scanned, 0);
        self.inner.exists(path)
    }
}
