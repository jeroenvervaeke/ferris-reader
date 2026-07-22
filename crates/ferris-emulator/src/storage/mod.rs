//! Host-side [`Storage`](ferris_hal::Storage) implementations.
//!
//! The firmware's storage is the SD card; on the host the same trait is backed
//! by two independent, unrelated backends:
//! - [`MemoryStorage`] — deterministic in-memory store for tests (including
//!   "reboot" tests that hand one store to two consecutive emulators).
//! - [`DirStorage`] — a real host directory mounted as the card, for the
//!   interactive front-end.

mod counting;
mod dir;
mod memory;

pub use counting::{CountingStorage, LatencyModel, StorageMetrics, StorageProbe};
pub use dir::DirStorage;
pub use memory::MemoryStorage;
