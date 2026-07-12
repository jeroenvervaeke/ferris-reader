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
