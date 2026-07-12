//! Where ferris keeps its state on the storage medium: the `/ferris` directory
//! and every file under it. One owner for the on-card layout, so the shared
//! `/ferris` prefix isn't re-hardcoded across the settings, recents, progress
//! and cache modules — each imports its path from here.

/// Directory on the storage medium holding every ferris state file
/// (settings, recent books, reading progress, book caches) — the role of
/// CrossPoint's `.crosspoint/`. Living on the card means user state survives
/// reflashing and travels with the card. Not dot-prefixed like CrossPoint's: a
/// leading dot is an invalid FAT 8.3 short name and the device FAT layer
/// (embedded-sdmmc) cannot create long-file-name entries, so the name must be
/// 8.3-clean. The library browser hides it by name instead.
pub const FERRIS_DIR: &str = "/ferris";

/// Where the settings blob lives on storage.
pub const SETTINGS_PATH: &str = "/ferris/settings.bin";

/// The recent-books list.
pub const RECENT_PATH: &str = "/ferris/recent.txt";

/// Per-book reading progress.
pub const PROGRESS_PATH: &str = "/ferris/progress.txt";

/// Directory holding decoded book caches (`<hash>.fbk`, plus build markers).
pub const CACHE_DIR: &str = "/ferris/cache";
