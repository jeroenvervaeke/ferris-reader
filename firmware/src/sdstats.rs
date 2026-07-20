//! SD time accounting shared by the storage drivers: how much of a
//! main-loop action was spent inside SD I/O, split into data reads / data
//! writes / metadata (path walks, length, existence). The runner resets this
//! per action and folds it into the `[DBG] perf` line, so a decode slice's
//! wall time is attributable to I/O vs CPU on real hardware (the evidence
//! #41's overlap proposal was re-scoped against: CPU is ~9% of a long decode
//! slice — per-op FAT walks and the card's write-program latency are where
//! the time goes).

use core::sync::atomic::Ordering::Relaxed;

use portable_atomic::AtomicU32;

pub struct SdStats {
    pub read_us: AtomicU32,
    pub read_bytes: AtomicU32,
    pub write_us: AtomicU32,
    pub write_bytes: AtomicU32,
    pub meta_us: AtomicU32,
}

pub static STATS: SdStats = SdStats {
    read_us: AtomicU32::new(0),
    read_bytes: AtomicU32::new(0),
    write_us: AtomicU32::new(0),
    write_bytes: AtomicU32::new(0),
    meta_us: AtomicU32::new(0),
};

/// Snapshot-and-reset the SD accounting:
/// `(read_us, read_bytes, write_us, write_bytes, meta_us)`.
pub fn take_stats() -> (u32, u32, u32, u32, u32) {
    (
        STATS.read_us.swap(0, Relaxed),
        STATS.read_bytes.swap(0, Relaxed),
        STATS.write_us.swap(0, Relaxed),
        STATS.write_bytes.swap(0, Relaxed),
        STATS.meta_us.swap(0, Relaxed),
    )
}

/// Add the wall time since `start` to `bucket`.
pub fn account(bucket: &AtomicU32, start: embassy_time::Instant) {
    let us = u32::try_from(start.elapsed().as_micros()).unwrap_or(u32::MAX);
    bucket.fetch_add(us, Relaxed);
}

/// Add `n` bytes to `counter`, saturating.
pub fn account_bytes(counter: &AtomicU32, n: usize) {
    counter.fetch_add(u32::try_from(n).unwrap_or(u32::MAX), Relaxed);
}
