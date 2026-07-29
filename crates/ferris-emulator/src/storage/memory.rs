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

    /// Make an independent deep copy. Regular [`Clone`] intentionally shares
    /// state for reboot tests; benchmarks use `fork` to reset each iteration to
    /// an identical cache/progress snapshot without timing fixture setup.
    #[must_use]
    pub fn fork(&self) -> Self {
        let tree = self.inner.lock().unwrap().clone();
        Self {
            inner: Arc::new(Mutex::new(tree)),
        }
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
        for (name, bytes) in &tree.files {
            if let Some(rest) = name.strip_prefix(&prefix) {
                match rest.split_once('/') {
                    None => visit(DirEntry {
                        name: rest,
                        is_dir: false,
                        size: bytes.len() as u64,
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
                size: 0,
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

    fn write_at(&mut self, path: &str, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        let offset = usize::try_from(offset).map_err(|_| StorageError::Io)?;
        let end = offset.checked_add(bytes.len()).ok_or(StorageError::Io)?;
        let mut tree = self.inner.lock().unwrap();
        let file = tree.files.entry(path.to_string()).or_default();
        file.resize(file.len().max(end), 0);
        file[offset..end].copy_from_slice(bytes);
        Ok(())
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        let mut tree = self.inner.lock().unwrap();
        tree.dirs.insert(path.to_string());
        Ok(())
    }

    fn remove_file(&mut self, path: &str) -> Result<(), StorageError> {
        let mut tree = self.inner.lock().unwrap();
        if tree.files.remove(path).is_some() {
            Ok(())
        } else if tree.dirs.contains(path) {
            // Refuse directories: `remove_file` drops files only.
            Err(StorageError::Io)
        } else {
            Err(StorageError::NotFound)
        }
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

#[derive(Debug, Clone, Default)]
struct MemoryTree {
    files: BTreeMap<String, Vec<u8>>,
    dirs: BTreeSet<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_file_deletes_a_file() {
        let mut store = MemoryStorage::new();
        store.seed("/ferris/book.epub", b"data");
        assert_eq!(store.remove_file("/ferris/book.epub"), Ok(()));
        assert!(!store.exists("/ferris/book.epub"));
    }

    #[test]
    fn remove_file_reports_not_found_for_a_missing_path() {
        let mut store = MemoryStorage::new();
        assert_eq!(
            store.remove_file("/ferris/gone.epub"),
            Err(StorageError::NotFound)
        );
    }

    #[test]
    fn remove_file_refuses_a_directory() {
        let mut store = MemoryStorage::new();
        store.seed_dir("/ferris/cache");
        assert_eq!(store.remove_file("/ferris/cache"), Err(StorageError::Io));
        assert!(store.exists("/ferris/cache"), "the directory survives");
    }

    #[test]
    fn read_dir_reports_file_sizes_and_zero_for_dirs() {
        let mut store = MemoryStorage::new();
        store.seed("/ferris/book.epub", b"twelve bytes");
        store.seed("/ferris/cache/0.fbk", b"section");
        let mut entries: Vec<(String, bool, u64)> = Vec::new();
        store
            .read_dir("/ferris", &mut |e| {
                entries.push((e.name.to_string(), e.is_dir, e.size))
            })
            .unwrap();
        entries.sort();
        assert_eq!(
            entries,
            vec![
                ("book.epub".to_string(), false, 12),
                ("cache".to_string(), true, 0),
            ]
        );
    }

    #[test]
    fn fork_is_independent_while_clone_still_models_a_reboot() {
        let store = MemoryStorage::new();
        store.seed("/book", b"original");
        let shared = store.clone();
        let fork = store.fork();

        store.seed("/book", b"changed");
        assert_eq!(shared.file("/book").as_deref(), Some(b"changed".as_slice()));
        assert_eq!(fork.file("/book").as_deref(), Some(b"original".as_slice()));
    }
}
