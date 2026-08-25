//! The in-memory copy of the promoted release.
//!
//! Holding the manifest and image here is what keeps an object store hiccup
//! from taking the installer down, and what stops a dark store from costing
//! every visitor a full request timeout.

use std::{
    sync::{PoisonError, RwLock, RwLockWriteGuard},
    time::{Duration, Instant},
};

use bytes::Bytes;

use super::manifest::{Release, Sha256Hex};

/// How long a failing object store is left alone. Without it every visitor
/// pays the full request timeout, twice over for a cold image, for as long as
/// the store stays dark.
const RETRY_BACKOFF: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct Cached(RwLock<Cache>);

#[derive(Default)]
struct Cache {
    manifest: Option<CachedManifest>,
    image: Option<CachedImage>,
    /// When the object store last failed, so it can be left alone briefly.
    failed: Option<Instant>,
}

struct CachedManifest {
    bytes: Bytes,
    release: Release,
    fetched: Instant,
}

struct CachedImage {
    sha256: Sha256Hex,
    bytes: Bytes,
}

impl Cached {
    /// The cached manifest, or `None` past `ttl`. Passing no `ttl` accepts a
    /// stale one, which is what keeps the installer up while the store is down.
    pub(super) fn manifest(&self, ttl: Option<Duration>) -> Option<(Bytes, Release)> {
        let cache = self.guard();
        let cached = cache.manifest.as_ref()?;
        match ttl {
            Some(ttl) if cached.fetched.elapsed() >= ttl => None,
            _ => Some((cached.bytes.clone(), cached.release.clone())),
        }
    }

    pub(super) fn put_manifest(&self, bytes: Bytes, release: Release) {
        self.guard().manifest = Some(CachedManifest {
            bytes,
            release,
            fetched: Instant::now(),
        });
    }

    pub(super) fn image(&self, release: &Release) -> Option<Bytes> {
        let cache = self.guard();
        let cached = cache.image.as_ref()?;
        (cached.sha256 == release.sha256).then(|| cached.bytes.clone())
    }

    pub(super) fn put_image(&self, sha256: Sha256Hex, bytes: Bytes) {
        self.guard().image = Some(CachedImage { sha256, bytes });
    }

    /// Whether the object store failed recently enough to be left alone.
    pub(super) fn failing(&self) -> bool {
        self.guard()
            .failed
            .is_some_and(|at| at.elapsed() < RETRY_BACKOFF)
    }

    pub(super) fn mark_failure(&self) {
        self.guard().failed = Some(Instant::now());
    }

    pub(super) fn clear_failure(&self) {
        self.guard().failed = None;
    }

    /// Recovered rather than abandoned if a reader panicked while holding the
    /// lock. The fields carry no invariant spanning them, so a poisoned guard
    /// still holds usable data — and discarding it would silently and
    /// permanently disable the fallback that keeps the installer up.
    fn guard(&self) -> RwLockWriteGuard<'_, Cache> {
        self.0.write().unwrap_or_else(PoisonError::into_inner)
    }
}
