//! In-memory [`Storage`]: a deterministic host store for tests, including
//! "reboot" tests that hand one store (via `Clone`) to two consecutive
//! emulators.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use ferris_hal::{DirEntry, Storage, StorageError};

/// In-memory store. `Clone` shares the same backing tree, which is how a
/// test emulates a reboot: build two emulators from clones of one store.
/// (`Arc<Mutex>` rather than `Rc<RefCell>` because the interactive
/// front-end drives the emulator from request threads.)
#[derive(Debug, Clone, Default)]
pub struct MemoryStorage {
    inner: Arc<Mutex<MemoryTree>>,
}

impl MemoryStorage {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Seed a file (creating implied parent directories), for tests that
    /// need content in place before boot.
    pub fn seed(&self, path: &str, bytes: &[u8]) {
        let mut tree = self.inner.lock().unwrap();
        tree.files.insert(path.to_string(), bytes.to_vec());
    }

    /// Seed an (empty) directory.
    pub fn seed_dir(&self, path: &str) {
        self.inner.lock().unwrap().dirs.insert(path.to_string());
    }

    /// Current bytes of a file, for asserting persistence in tests.
    #[must_use]
    pub fn file(&self, path: &str) -> Option<Vec<u8>> {
        self.inner.lock().unwrap().files.get(path).cloned()
    }

    /// Every stored file path, for tests asserting a cache artifact exists whose
    /// exact name (e.g. a content-hashed cache directory) isn't known up front.
    #[must_use]
    pub fn paths(&self) -> Vec<String> {
        self.inner.lock().unwrap().files.keys().cloned().collect()
    }

    /// Delete a file, for prune/vanished-book tests.
    pub fn delete(&self, path: &str) {
        self.inner.lock().unwrap().files.remove(path);
    }
}

impl Storage for MemoryStorage {
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        let tree = self.inner.lock().unwrap();
        let prefix = if path == "/" {
            "/".to_string()
        } else {
            format!("{path}/")
        };
        // Files directly under `path`; deeper paths and explicitly created
        // children imply directories.
        let mut child_dirs = BTreeSet::new();
        for name in tree.files.keys() {
            if let Some(rest) = name.strip_prefix(&prefix) {
                match rest.split_once('/') {
                    None => visit(DirEntry {
                        name: rest,
                        is_dir: false,
                    }),
                    Some((dir, _)) => {
                        child_dirs.insert(dir.to_string());
                    }
                }
            }
        }
        for name in &tree.dirs {
            if let Some(rest) = name.strip_prefix(&prefix) {
                if !rest.is_empty() && !rest.contains('/') {
                    child_dirs.insert(rest.to_string());
                }
            }
        }
        for dir in &child_dirs {
            visit(DirEntry {
                name: dir,
                is_dir: true,
            });
        }
        Ok(())
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        let tree = self.inner.lock().unwrap();
        let bytes = tree.files.get(path).ok_or(StorageError::NotFound)?;
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        let tree = self.inner.lock().unwrap();
        let bytes = tree.files.get(path).ok_or(StorageError::NotFound)?;
        let start = (offset as usize).min(bytes.len());
        let n = (bytes.len() - start).min(buf.len());
        buf[..n].copy_from_slice(&bytes[start..start + n]);
        Ok(n)
    }

    fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        let tree = self.inner.lock().unwrap();
        let bytes = tree.files.get(path).ok_or(StorageError::NotFound)?;
        Ok(bytes.len() as u64)
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let mut tree = self.inner.lock().unwrap();
        tree.files.insert(path.to_string(), bytes.to_vec());
        Ok(())
    }

    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let mut tree = self.inner.lock().unwrap();
        tree.files
            .entry(path.to_string())
            .or_default()
            .extend_from_slice(bytes);
        Ok(())
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        let mut tree = self.inner.lock().unwrap();
        tree.dirs.insert(path.to_string());
        Ok(())
    }

    fn exists(&mut self, path: &str) -> bool {
        let tree = self.inner.lock().unwrap();
        tree.files.contains_key(path)
            || tree.dirs.contains(path)
            || path == "/"
            // A directory implied by a deeper file also exists.
            || tree.files.keys().any(|f| {
                f.strip_prefix(path)
                    .is_some_and(|rest| rest.starts_with('/'))
            })
    }
}

#[derive(Debug, Default)]
struct MemoryTree {
    files: BTreeMap<String, Vec<u8>>,
    dirs: BTreeSet<String>,
}
