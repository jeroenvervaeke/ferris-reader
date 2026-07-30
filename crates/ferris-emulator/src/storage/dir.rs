//! Directory-backed [`Storage`]: a host directory mounted as the storage
//! medium — the interactive front-end's "SD card". Drop books into the folder
//! and browse them; a missing root emulates a device without a card.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use ferris_hal::{DirEntry, Storage, StorageError};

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
            let size = if is_dir {
                0
            } else {
                entry.metadata().map(|m| m.len()).unwrap_or(0)
            };
            visit(DirEntry {
                name: &name.to_string_lossy(),
                is_dir,
                size,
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

    fn write_at(&mut self, path: &str, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        let file = self.resolve(path)?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(file)
            .map_err(map_io)?;
        file.seek(SeekFrom::Start(offset)).map_err(map_io)?;
        file.write_all(bytes).map_err(map_io)
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        let dir = self.resolve(path)?;
        match std::fs::create_dir(dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(map_io(e)),
        }
    }

    fn remove_file(&mut self, path: &str) -> Result<(), StorageError> {
        let file = self.resolve(path)?;
        // `std::fs::remove_file` errors on a directory (EISDIR/EPERM), which
        // `map_io` collapses to `Io` — the trait's refuse-directories contract.
        std::fs::remove_file(file).map_err(map_io)
    }

    fn exists(&mut self, path: &str) -> bool {
        self.resolve(path).map(|p| p.exists()).unwrap_or(false)
    }
}

fn map_io(e: std::io::Error) -> StorageError {
    match e.kind() {
        std::io::ErrorKind::NotFound => StorageError::NotFound,
        _ => StorageError::Io,
    }
}
