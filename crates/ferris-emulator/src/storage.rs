//! Host-side [`Storage`] implementations.
//!
//! The firmware's storage is the SD card; on the host the same trait is
//! backed by memory (deterministic tests, including "reboot" tests that
//! hand one store to two consecutive emulators) or a real directory (the
//! interactive front-end mounts a host folder as the card, so you can drop
//! books in it and browse them).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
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

#[derive(Debug, Default)]
struct MemoryTree {
    files: BTreeMap<String, Vec<u8>>,
    dirs: BTreeSet<String>,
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

/// A host directory mounted as the storage medium — the interactive
/// emulator's "SD card". A missing root reports [`StorageError::NotAvailable`]
/// on every operation, emulating a device without a card.
#[derive(Debug)]
pub struct DirStorage {
    root: PathBuf,
}

impl DirStorage {
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Map a storage path ("/dir/file") onto the host filesystem. Rejects
    /// `..` segments so a hostile path can never escape the root.
    fn resolve(&self, path: &str) -> Result<PathBuf, StorageError> {
        if !self.root.is_dir() {
            return Err(StorageError::NotAvailable);
        }
        if path.split('/').any(|seg| seg == "..") {
            return Err(StorageError::NotFound);
        }
        Ok(self.root.join(path.trim_start_matches('/')))
    }
}

fn map_io(e: std::io::Error) -> StorageError {
    match e.kind() {
        std::io::ErrorKind::NotFound => StorageError::NotFound,
        _ => StorageError::Io,
    }
}

impl Storage for DirStorage {
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        let dir = self.resolve(path)?;
        for entry in std::fs::read_dir(dir).map_err(map_io)? {
            let entry = entry.map_err(map_io)?;
            let name = entry.file_name();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            visit(DirEntry {
                name: &name.to_string_lossy(),
                is_dir,
            });
        }
        Ok(())
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        let file = self.resolve(path)?;
        let mut file = std::fs::File::open(file).map_err(map_io)?;
        // Read only what fits — books can be megabytes, `buf` is bounded.
        let mut filled = 0;
        while filled < buf.len() {
            let n = file.read(&mut buf[filled..]).map_err(map_io)?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        Ok(filled)
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        let file = self.resolve(path)?;
        let mut file = std::fs::File::open(file).map_err(map_io)?;
        // Seeking past EOF is legal and leaves reads returning 0 — the reader
        // treats a short/empty read as end-of-book.
        file.seek(SeekFrom::Start(offset)).map_err(map_io)?;
        let mut filled = 0;
        while filled < buf.len() {
            let n = file.read(&mut buf[filled..]).map_err(map_io)?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        Ok(filled)
    }

    fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        let file = self.resolve(path)?;
        Ok(std::fs::metadata(file).map_err(map_io)?.len())
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let file = self.resolve(path)?;
        std::fs::write(file, bytes).map_err(map_io)
    }

    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let file = self.resolve(path)?;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)
            .and_then(|mut f| f.write_all(bytes))
            .map_err(map_io)
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        let dir = self.resolve(path)?;
        match std::fs::create_dir(dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(map_io(e)),
        }
    }

    fn exists(&mut self, path: &str) -> bool {
        self.resolve(path).map(|p| p.exists()).unwrap_or(false)
    }
}
