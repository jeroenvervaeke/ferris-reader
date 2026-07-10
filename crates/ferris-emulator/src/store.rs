//! Host-side [`SettingsStore`] implementations.
//!
//! The firmware persists the settings blob to raw flash; on the host the
//! same trait is backed by memory (deterministic tests, including
//! "reboot" tests that hand one store to two consecutive emulators) or a
//! file (the interactive front-end, so clicked settings survive restarts).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use ferris_hal::SettingsStore;

/// In-memory store. `Clone` shares the same backing blob, which is how a
/// test emulates a reboot: build two emulators from clones of one store.
/// (`Arc<Mutex>` rather than `Rc<RefCell>` because the interactive
/// front-end drives the emulator from request threads.)
#[derive(Debug, Clone, Default)]
pub struct MemorySettingsStore {
    blob: Arc<Mutex<Option<Vec<u8>>>>,
}

impl MemorySettingsStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A store pre-seeded with a blob — for tests that need specific
    /// initial settings (or deliberate garbage).
    #[must_use]
    pub fn with_blob(blob: &[u8]) -> Self {
        Self {
            blob: Arc::new(Mutex::new(Some(blob.to_vec()))),
        }
    }
}

impl SettingsStore for MemorySettingsStore {
    fn load(&mut self, buf: &mut [u8]) -> Option<usize> {
        let blob = self.blob.lock().unwrap();
        let bytes = blob.as_ref()?;
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        Some(n)
    }

    fn save(&mut self, bytes: &[u8]) {
        *self.blob.lock().unwrap() = Some(bytes.to_vec());
    }
}

/// File-backed store for the interactive emulator binary.
#[derive(Debug)]
pub struct FileSettingsStore {
    path: PathBuf,
}

impl FileSettingsStore {
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl SettingsStore for FileSettingsStore {
    fn load(&mut self, buf: &mut [u8]) -> Option<usize> {
        // A missing file is the normal first run; any other error also just
        // means "no stored settings" (the schema validates content anyway).
        let bytes = std::fs::read(&self.path).ok()?;
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        Some(n)
    }

    fn save(&mut self, bytes: &[u8]) {
        if let Err(e) = std::fs::write(&self.path, bytes) {
            eprintln!("settings save to {} failed: {e}", self.path.display());
        }
    }
}
