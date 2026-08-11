//! The per-page image cache: decoded pixels for the visible page's pictures
//! (plus warmed neighbours), shared under a byte budget so images can never
//! exhaust the device heap, and the tones collapse that lets B&W modes present
//! in a single refresh.

use alloc::string::String;
use alloc::vec::Vec;

use ferris_hal::Storage;

use crate::book::image::BandImage;
use crate::doc::paginate::{LineFragment, PageItem, Pager};
use crate::doc::ImageId;
use crate::render::{GrayImage, ImageData, ToneMap};
use crate::settings::ImageTones;

use super::ReaderActivity;

/// Byte budget for the visible page's decoded image pixels once the book is
/// fully decoded. A full-page chart at the X3's content width is ~118 KB of
/// packed 2bpp (480×~984), so this holds one full-page figure with headroom
/// for small inline ones; images past the budget draw as placeholder boxes
/// instead of exhausting the device's 256 KB heap.
pub(super) const MAX_PAGE_IMAGE_BYTES: usize = 128 * 1024;

/// The tighter budget while the background decode is running — its inflate
/// windows, row buffers, and (since the batch-size bump) the warmed pool own
/// that headroom then. 16 KB: small and mid-size figures still show; larger
/// ones fill in when the decode finishes (the per-slice image sync repaints
/// them). At 32 KB the decode's tightest sections had no contiguous slack
/// left on device and burned their retries on transient allocations.
const MAX_PAGE_IMAGE_BYTES_DECODING: usize = 16 * 1024;

/// Tallest image the "B&W small" tones mode collapses: inline equation strips
/// and symbols run ~12–30 px at the stored size, so this catches them all
/// with headroom while every real figure stays comfortably above it.
const SMALL_IMAGE_BW_MAX_HEIGHT: u16 = 64;

/// The pager holds at most 64 page items and 64 inline-image anchors.
const MAX_PAGE_IMAGE_IDS: usize = 128;
const MAX_PAGE_ALT_BYTES: usize = 2048;

pub(super) type PageImageIds = heapless::Vec<ImageId, MAX_PAGE_IMAGE_IDS>;

/// One entry of the reader's per-page image cache: either the decoded pixels
/// themselves (small images, under the byte budget) or a [`BandImage`] handle
/// the renderer streams from the `.fim` at draw time (images the budget — or
/// the fragmented heap — can't hold whole; #57).
pub(super) enum PageImage {
    Resident(GrayImage),
    Banded(BandImage),
}

impl PageImage {
    /// Heap bytes this entry holds against the page-image budget. A banded
    /// entry keeps its pixels on the card — its handle costs no budget.
    pub(super) fn byte_len(&self) -> usize {
        match self {
            PageImage::Resident(image) => image.byte_len(),
            PageImage::Banded(_) => 0,
        }
    }

    /// The draw-time view of this entry.
    pub(super) fn data(&self) -> ImageData<'_> {
        match self {
            PageImage::Resident(image) => ImageData::Resident(image),
            PageImage::Banded(band) => ImageData::Banded(band),
        }
    }
}

impl ReaderActivity {
    /// Resolve and open a tiny banded handle for the first image on the book's
    /// front page. Called only when the menu is requested; the pixels stay on
    /// storage and are collapsed to B&W, so this adds neither TTFR work nor a
    /// large resident allocation/grayscale pass.
    pub(super) fn ensure_cover(&mut self, storage: &mut dyn Storage) {
        use core::fmt::Write as _;

        let page = self.page_numbers();
        let complete = self.build.is_none() && self.decode_retry.is_none();
        if self.menu_details.is_none() {
            self.menu_details = crate::book::try_boxed(super::MenuDetails::default());
        }
        let Some(details) = self.menu_details.as_deref_mut() else {
            return;
        };
        details.page_text.clear();
        if let Some((page, total)) = page {
            let _ = write!(details.page_text, "Page {page} of {total}");
        }
        if details.cover.is_some() || details.cover_checked {
            return;
        }
        let Some(dir) = self.image_dir.as_deref() else {
            details.cover_checked = true;
            return;
        };
        let image = self
            .body
            .pager_mut()
            .and_then(|pager| pager.front_page_image(storage));
        let Some(image) = image else {
            if complete {
                if let Some(details) = self.menu_details.as_deref_mut() {
                    details.cover_checked = true;
                }
            }
            return;
        };
        if let Some(pixels) = load_page_image(dir, image.id, ImageTones::BwAll, 0, storage) {
            if let Some(details) = self.menu_details.as_deref_mut() {
                details.cover = Some(super::CoverImage { image, pixels });
                details.cover_checked = true;
            }
        } else if complete {
            if let Some(details) = self.menu_details.as_deref_mut() {
                details.cover_checked = true;
            }
        }
    }

    /// Keep visible pictures drawable while bounding their resident pixels for
    /// Contents. Small images stay in RAM; only pages above the decode-safe
    /// budget are converted to tiny banded handles.
    pub(super) fn park_page_images(&mut self, storage: &mut dyn Storage) {
        let Some(pager) = self.body.pager() else {
            return;
        };
        collect_page_image_ids(pager, &mut self.page_image_ids);
        self.page_images
            .retain(|(id, _)| self.page_image_ids.contains(id));
        let Some(dir) = self.image_dir.as_deref() else {
            return;
        };
        let mut resident: usize = self
            .page_images
            .iter()
            .map(|(_, image)| image.byte_len())
            .sum();
        if resident <= MAX_PAGE_IMAGE_BYTES_DECODING {
            self.prefetched_at = None;
            return;
        }
        let tones = self.settings.image_tones;
        for (id, image) in &mut self.page_images {
            let bytes = image.byte_len();
            if resident > MAX_PAGE_IMAGE_BYTES_DECODING && bytes > 0 {
                if let Some(banded) = load_page_image(dir, *id, tones, 0, storage) {
                    *image = banded;
                    resident = resident.saturating_sub(bytes);
                }
            }
        }
        self.prefetched_at = None;
    }

    /// Build a storage-backed copy of every currently drawable visible image.
    /// The live cache is untouched unless the whole snapshot succeeds.
    pub(super) fn banded_visible_page_images(
        &mut self,
        storage: &mut dyn Storage,
    ) -> Option<Vec<(ImageId, PageImage)>> {
        let Some(pager) = self.body.pager() else {
            return Some(Vec::new());
        };
        collect_page_image_ids(pager, &mut self.page_image_ids);
        let count = self
            .page_image_ids
            .iter()
            .filter(|&&id| self.has_page_image(id))
            .count();
        let mut snapshot = Vec::new();
        snapshot.try_reserve_exact(count).ok()?;
        if count == 0 {
            return Some(snapshot);
        }
        let dir = self.image_dir.as_deref()?;
        let tones = self.settings.image_tones;
        for &id in &self.page_image_ids {
            if self.has_page_image(id) {
                snapshot.push((id, load_page_image(dir, id, tones, 0, storage)?));
            }
        }
        Some(snapshot)
    }

    /// Whether every storage-backed cache entry can still be opened.
    pub(super) fn page_image_cache_available(
        &self,
        cache: &[(ImageId, PageImage)],
        tones: ImageTones,
        storage: &mut dyn Storage,
    ) -> bool {
        let Some(dir) = self.image_dir.as_deref() else {
            return cache.is_empty();
        };
        cache
            .iter()
            .all(|(id, _)| load_page_image(dir, *id, tones, 0, storage).is_some())
    }

    /// The pixels or fallback text for image `id` on the visible page.
    pub(super) fn page_image(&self, id: ImageId) -> ImageData<'_> {
        if let Some((_, image)) = self
            .page_images
            .iter()
            .find(|(image_id, _)| *image_id == id)
        {
            return image.data();
        }
        self.page_alts
            .iter()
            .find(|(image_id, _)| *image_id == id)
            .and_then(|(_, alt)| alt.as_deref())
            .map_or(ImageData::Missing, ImageData::Alt)
    }

    /// Whether image `id` has drawable pixels (resident or banded).
    pub(super) fn has_page_image(&self, id: ImageId) -> bool {
        self.page_images.iter().any(|(image_id, _)| *image_id == id)
    }

    /// Reload [`page_images`](ReaderActivity::page_images) to match the visible
    /// page: serve the still-loaded ones (including prefetched neighbours — the
    /// fast path where a turn touches no storage), load the missing ones from
    /// the cache directory, and stop once the byte budget is spent (later
    /// images draw as placeholders rather than exhausting the heap). Off-page
    /// entries are *kept* while everything visible is present; they are dropped
    /// only to make room when a visible image actually needs loading. Called
    /// wherever the visible page changes — open, a page turn, a background
    /// repaint — and on every background slice, because a picture's pixels can
    /// finish decoding *after* its page is already showing (the record
    /// precedes the pixels). Returns whether a previously-missing image was
    /// loaded, so the caller can repaint the placeholder into the real
    /// picture.
    pub(super) fn sync_page_images(&mut self, storage: &mut dyn Storage) -> bool {
        crate::profile_scope!("page_images.sync");
        if self.image_dir.is_none() {
            return false;
        }
        let Some(pager) = self.body.pager() else {
            return false;
        };
        collect_page_image_ids(pager, &mut self.page_image_ids);
        self.page_alts.retain(|(id, _)| {
            self.page_image_ids.contains(id)
                && !self.page_images.iter().any(|(image_id, _)| image_id == id)
        });
        if self
            .page_image_ids
            .iter()
            .all(|&id| self.has_page_image(id))
        {
            // Every visible image is loaded. Keep the warm spares only while
            // storage-idle — during a decode (or its retry) the inflate
            // windows own that heap, exactly as before the prefetch existed.
            if self.build.is_some() || self.decode_retry.is_some() {
                self.page_images
                    .retain(|(id, _)| self.page_image_ids.contains(id));
            } else {
                // Idle: entries banded under the decode-time budget squeeze
                // upgrade to resident now that the full budget applies —
                // pixel-identical (no repaint owed), but a resident present
                // stops paying the per-pass `.fim` reads.
                self.upgrade_banded_images(storage);
            }
            return false;
        }
        // A visible image needs a cold load: give it the whole budget by
        // evicting the off-page spares first (they are RAM-only — the coming
        // load pays the storage walk either way).
        self.page_images
            .retain(|(id, _)| self.page_image_ids.contains(id));
        let gained = self.load_collected_page_images(storage);
        self.page_alts
            .retain(|(id, _)| !self.page_images.iter().any(|(image_id, _)| image_id == id));
        self.load_collected_page_alts(storage) || gained
    }

    /// Load the ids currently in the reusable page scratch without evicting
    /// anything already cached. Returns whether any missing pixels arrived.
    fn load_collected_page_images(&mut self, storage: &mut dyn Storage) -> bool {
        let Some(dir) = self.image_dir.as_deref() else {
            return false;
        };
        let cap = self.image_bytes_cap();
        let tones = self.settings.image_tones;
        let page_images = &mut self.page_images;
        let mut budget = cap.saturating_sub(page_images.iter().map(|(_, i)| i.byte_len()).sum());
        let mut gained = false;
        for &id in &self.page_image_ids {
            if page_images.iter().any(|(image_id, _)| *image_id == id) {
                continue;
            }
            let Some(image) = load_page_image(dir, id, tones, budget, storage) else {
                continue; // not decoded yet, or unreadable
            };
            budget = budget.saturating_sub(image.byte_len());
            if page_images.try_reserve(1).is_ok() {
                page_images.push((id, image));
                gained = true;
            }
        }
        gained
    }

    fn load_collected_page_alts(&mut self, storage: &mut dyn Storage) -> bool {
        // During a cold build a valid image has not landed yet. Wait for the
        // decode to settle so its `alt` tag adds no storage read to TTFR.
        if self.build.is_some() || self.decode_retry.is_some() {
            return false;
        }
        let Some(dir) = self.image_dir.as_deref() else {
            return false;
        };
        let mut used: usize = self
            .page_alts
            .iter()
            .filter_map(|(_, alt)| alt.as_ref())
            .map(String::len)
            .sum();
        let mut gained = false;
        for &id in &self.page_image_ids {
            if !id.has_alt()
                || self.has_page_image(id)
                || self.page_alts.iter().any(|(image_id, _)| *image_id == id)
                || used >= MAX_PAGE_ALT_BYTES
            {
                continue;
            }
            let alt = crate::book::image::load_alt(dir, id, storage);
            if alt
                .as_ref()
                .is_some_and(|text| used + text.len() > MAX_PAGE_ALT_BYTES)
            {
                continue;
            }
            if self.page_alts.try_reserve(1).is_err() {
                break;
            }
            if let Some(text) = &alt {
                used += text.len();
                gained = true;
            }
            self.page_alts.push((id, alt));
        }
        gained
    }

    /// Re-load banded entries as resident where the idle budget allows. An
    /// image first seen while the decode's 16 KB squeeze was on gets banded
    /// (that is what lets it show mid-decode at all); once the decode ends
    /// the full budget usually fits it, and resident pixels turn every later
    /// present of the page from storage reads back into a RAM blit. A load
    /// the budget — or the still-fragmented heap — refuses just stays
    /// banded: the picture keeps rendering either way.
    fn upgrade_banded_images(&mut self, storage: &mut dyn Storage) {
        let Some(dir) = self.image_dir.as_deref() else {
            return;
        };
        let tones = self.settings.image_tones;
        let cap = self.image_bytes_cap();
        let mut budget =
            cap.saturating_sub(self.page_images.iter().map(|(_, i)| i.byte_len()).sum());
        for (id, entry) in &mut self.page_images {
            let PageImage::Banded(band) = &*entry else {
                continue;
            };
            let payload = GrayImage::stride(band.width()) * band.height() as usize;
            if payload > budget {
                continue; // genuinely large — banding is its permanent home
            }
            let Some(mut image) = crate::book::image::load(dir, *id, budget, storage) else {
                continue;
            };
            image.apply_tone(tone_map(tones, image.height()));
            budget = budget.saturating_sub(image.byte_len());
            *entry = PageImage::Resident(image);
        }
    }

    /// The background loop owes a prefetch pass: the book is fully decoded and
    /// the visible page's neighbours haven't been warmed since the last page
    /// change. (While decoding, the tight image budget belongs to the visible
    /// page and the heap to the inflate windows — no prefetch.)
    pub(super) fn wants_prefetch(&self) -> bool {
        self.page_presented
            && self.build.is_none()
            // While a decode is stalled on storage errors, don't multiply the
            // sick card's load with peek layouts (their read errors would also
            // mark the pager errored, bricking the visible page).
            && self.decode_retry.is_none()
            && self.image_dir.is_some()
            && self
                .body
                .pager()
                .is_some_and(|p| !p.errored() && self.prefetched_at != Some(p.position()))
    }

    /// Warm the prev/next pages' images into
    /// [`page_images`](ReaderActivity::page_images) so the coming page turn
    /// touches no storage — each cold image load is two FAT path walks (~450 ms
    /// on device), which is most of a slow turn. Runs as one background slice
    /// after every page change: peeks at both neighbouring pages, then loads
    /// whatever is missing within what the shared budget has left after the
    /// visible page.
    ///
    /// The peeks use paired page turns, never [`Pager::seek`] — a seek clears
    /// the Prev history, which would put the bounded history rebuild back
    /// inside the user's next Prev press (the exact latency this prefetch
    /// exists to remove). Forward: turn, then pop straight back (`O(1)` — the
    /// turn just pushed the stack entry the pop consumes). Backward: a real
    /// Prev — whose first run after an open absorbs the one-off history
    /// rebuild into this background slice, making the user's own first Prev a
    /// pop — then the pinned Next returns exactly to the visible page.
    pub(super) fn prefetch_neighbor_images(
        &mut self,
        storage: &mut dyn Storage,
        _pool: &mut crate::book::InflatePool,
    ) -> bool {
        // Visible page first: any placeholder whose pixels have since become
        // loadable fills in here — the catch-all for every "background went
        // idle with an empty box on screen" path (two distinct ones were
        // found on device; this covers the class).
        let repaint = self.sync_page_images(storage);
        let Some(position) = self.body.pager().map(Pager::position) else {
            return repaint;
        };
        // Mark up front: even a partial pass (budget exhausted, images not yet
        // decoded) shouldn't re-run until the page changes again.
        self.prefetched_at = Some(position);
        let moved_next = self
            .body
            .pager_mut()
            .is_some_and(|pager| pager.next_page(storage));
        if moved_next {
            if let Some(pager) = self.body.pager() {
                collect_page_image_ids(pager, &mut self.page_image_ids);
            }
            self.load_collected_page_images(storage);
            if let Some(pager) = self.body.pager_mut() {
                pager.prev_page(storage);
            }
        }
        let moved_prev = self
            .body
            .pager_mut()
            .is_some_and(|pager| pager.prev_page(storage));
        if moved_prev {
            if let Some(pager) = self.body.pager() {
                collect_page_image_ids(pager, &mut self.page_image_ids);
            }
            self.load_collected_page_images(storage);
            if let Some(pager) = self.body.pager_mut() {
                pager.next_page(storage);
            }
        }
        if let Some(pager) = self.body.pager() {
            collect_page_image_ids(pager, &mut self.page_image_ids);
        }
        repaint
    }

    /// The shared byte cap for [`page_images`](ReaderActivity::page_images)
    /// right now. A pending decode retry and the settings preview use the same
    /// safe cap: the former reserves its rebuild window, while the latter may
    /// retain a TOC and its original-page rollback cache.
    fn image_bytes_cap(&self) -> usize {
        if self.reading_settings.is_some() || self.build.is_some() || self.decode_retry.is_some() {
            MAX_PAGE_IMAGE_BYTES_DECODING
        } else {
            MAX_PAGE_IMAGE_BYTES
        }
    }

    /// The background loop owes an image backfill: the whole book is decoded
    /// (so the pool has freed and the heap recovered — the only window a
    /// full-page image's buffers fit; #53), the visible page has an image whose
    /// pixels aren't loaded, and this page hasn't been settled yet. Cheap — no
    /// storage, only the in-memory `page_images` — so it is safe in
    /// [`has_background_work`](crate::activity::Activity::has_background_work).
    /// The background phase does the storage check and the decode; a page of
    /// loaded (or no) images owes nothing here.
    pub(super) fn wants_image_backfill(&self) -> bool {
        if self.build.is_some() || self.map_build.is_some() || self.decode_retry.is_some() {
            return false;
        }
        let Some(pager) = self.body.pager() else {
            return false;
        };
        self.image_dir.is_some()
            && !pager.errored()
            && self.backfilled_at != Some(pager.position())
            && self
                .page_image_ids
                .iter()
                .copied()
                .any(|id| !self.has_page_image(id))
    }

    /// Re-decode one image the fragmented cold decode dropped, now that the
    /// build has finished and the heap recovered: pick the first visible image
    /// with no cached `.fim`, decode it from the archive (see
    /// [`backfill_image`](crate::book::backfill_image)), and load its pixels.
    /// Returns whether the page changed (a picture filled in). One image per
    /// call so a big cover never stalls input for long; when the page's images
    /// are all present or attempted, the page is marked done and the loop
    /// moves on.
    pub(super) fn backfill_page_image(
        &mut self,
        storage: &mut dyn Storage,
        pool: &mut crate::book::InflatePool,
    ) -> bool {
        let Some(dir) = self.image_dir.as_deref() else {
            return false;
        };
        let target = self.page_image_ids.iter().copied().find(|&id| {
            !self.has_page_image(id)
                && !self.backfill_failed.contains(&id)
                && crate::book::image::stored_dims(&crate::book::image::fim_path(dir, id), storage)
                    .is_none()
        });
        let Some(id) = target else {
            // Every visible image is present or already attempted — this page
            // is settled; don't re-check it until it changes.
            self.backfilled_at = self.body.pager().map(|pager| pager.position());
            return false;
        };
        let outcome =
            crate::book::backfill_image(&self.path, dir, self.content_width, id, pool, storage);
        self.backfill_diag = (id, outcome);
        if outcome != crate::book::Backfill::Ok {
            // Unbackfillable (hash miss, broken image): remember so the loop
            // skips it instead of retrying every slice. Bounded reserve — on
            // OOM just leave it, the position check still ends the page.
            if self.backfill_failed.try_reserve(1).is_ok() {
                self.backfill_failed.push(id);
            } else {
                self.backfilled_at = self.body.pager().map(|pager| pager.position());
            }
            return false;
        }
        self.sync_page_images(storage)
    }
}

/// Load the [`PageImage`] entry for image `id`: the decoded pixels resident
/// when they fit `budget` (the fast path — a page turn onto them touches no
/// storage), else a [`BandImage`] handle the renderer streams from the `.fim`
/// at draw time. `None` exactly when the `.fim` is missing or incomplete
/// (not decoded yet), so the placeholder/backfill machinery still applies.
fn load_page_image(
    dir: &str,
    id: ImageId,
    tones: ImageTones,
    budget: usize,
    storage: &mut dyn Storage,
) -> Option<PageImage> {
    if let Some(mut image) = crate::book::image::load(dir, id, budget, storage) {
        image.apply_tone(tone_map(tones, image.height()));
        return Some(PageImage::Resident(image));
    }
    // Over the budget, or the fragmented heap refused the whole bitmap — the
    // full-page-cover case (#57): band it from disk instead of dropping to a
    // placeholder.
    let band = BandImage::open(dir, id, storage, |_, height| tone_map(tones, height))?;
    Some(PageImage::Banded(band))
}

/// The [`ToneMap`] the image-tones setting applies to an image of `height`,
/// shared by the resident and banded load paths so both render identically
/// (see [`ImageTones`]). Small (equation-sized) images *darken* — their grays
/// are stroke antialiasing, and thresholding erases the light half of every
/// stroke (unreadable on device) — while large figures under "B&W"
/// *threshold*, keeping dithered midtones as black/white texture.
fn tone_map(tones: ImageTones, height: u16) -> ToneMap {
    let small = height <= SMALL_IMAGE_BW_MAX_HEIGHT;
    match tones {
        ImageTones::Gray => ToneMap::Keep,
        ImageTones::BwAll if small => ToneMap::Darken,
        ImageTones::BwAll => ToneMap::Collapse,
        ImageTones::BwSmall if small => ToneMap::Darken,
        ImageTones::BwSmall => ToneMap::Keep,
    }
}

/// Every image id the pager's current page shows — block-level figures and
/// inline images alike, deduplicated, in page order.
fn collect_page_image_ids(pager: &Pager, wanted: &mut PageImageIds) {
    wanted.clear();
    for i in 0..pager.item_count() {
        match pager.item(i) {
            // A block-level figure or own-row image.
            Some(PageItem::Image(image)) => push_page_image_id(wanted, image.id),
            // Inline images flowing within a line need preloading too.
            Some(PageItem::Line { .. }) => {
                for frag in pager.line_fragments(i) {
                    if let LineFragment::Image(image) = frag {
                        push_page_image_id(wanted, image.id);
                    }
                }
            }
            _ => {}
        }
    }
}

fn push_page_image_id(wanted: &mut PageImageIds, id: ImageId) {
    if !wanted.contains(&id) {
        debug_assert!(!wanted.is_full(), "pager image-id bound exceeded");
        let _ = wanted.push(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    /// A 4-pixel-wide image whose every row holds the levels `[0, 1, 2, 3]`
    /// (black, dark gray, light gray, white) — one of each, so every collapse
    /// rule is observable.
    fn ramp(height: u16) -> GrayImage {
        // MSB-first 2bpp packing: 0b00_01_10_11.
        GrayImage::new(4, height, vec![0x1B; height as usize]).expect("stride matches")
    }

    /// The first row's four levels, in x order.
    fn levels(image: &GrayImage) -> [u8; 4] {
        [
            image.level(0, 0),
            image.level(1, 0),
            image.level(2, 0),
            image.level(3, 0),
        ]
    }

    /// The resident load path in miniature: resolve the tone map for the
    /// image's height and apply it.
    fn apply_tones(tones: ImageTones, image: &mut GrayImage) {
        image.apply_tone(tone_map(tones, image.height()));
    }

    #[test]
    fn page_image_scratch_deduplicates_maximum_ids_in_page_order() {
        let mut ids = PageImageIds::new();
        // The two discovery sources at their combined bound: 64 block images,
        // then 64 inline anchors, with duplicates mixed through both.
        for id in 0..64 {
            push_page_image_id(&mut ids, ImageId::from_raw(id));
            push_page_image_id(&mut ids, ImageId::from_raw(id));
        }
        for id in 64..MAX_PAGE_IMAGE_IDS as u32 {
            push_page_image_id(&mut ids, ImageId::from_raw(id - 64));
            push_page_image_id(&mut ids, ImageId::from_raw(id));
        }
        assert!(ids.is_full());
        assert!(ids
            .iter()
            .map(|id| id.raw())
            .eq(0..MAX_PAGE_IMAGE_IDS as u32));
    }

    #[test]
    fn gray_mode_keeps_all_four_tones() {
        let mut image = ramp(SMALL_IMAGE_BW_MAX_HEIGHT + 1);
        apply_tones(ImageTones::Gray, &mut image);
        assert_eq!(levels(&image), [0, 1, 2, 3]);
        assert!(image.has_gray());
    }

    #[test]
    fn bw_all_darkens_a_small_image() {
        // Equation-sized: both grays ink black so thin strokes stay whole.
        let mut image = ramp(SMALL_IMAGE_BW_MAX_HEIGHT);
        apply_tones(ImageTones::BwAll, &mut image);
        assert_eq!(levels(&image), [0, 0, 0, 3]);
        assert!(!image.has_gray());
    }

    #[test]
    fn bw_all_thresholds_a_large_image() {
        // A real figure: dark gray goes black, light gray goes white.
        let mut image = ramp(SMALL_IMAGE_BW_MAX_HEIGHT + 1);
        apply_tones(ImageTones::BwAll, &mut image);
        assert_eq!(levels(&image), [0, 0, 3, 3]);
        assert!(!image.has_gray());
    }

    #[test]
    fn bw_small_darkens_only_up_to_the_height_cutoff() {
        let mut small = ramp(SMALL_IMAGE_BW_MAX_HEIGHT);
        apply_tones(ImageTones::BwSmall, &mut small);
        assert_eq!(levels(&small), [0, 0, 0, 3]);

        // One row taller: a figure, left in full gray.
        let mut large = ramp(SMALL_IMAGE_BW_MAX_HEIGHT + 1);
        apply_tones(ImageTones::BwSmall, &mut large);
        assert_eq!(levels(&large), [0, 1, 2, 3]);
        assert!(large.has_gray());
    }

    #[test]
    fn tone_map_matches_the_setting_and_size_matrix() {
        let small = SMALL_IMAGE_BW_MAX_HEIGHT;
        let large = SMALL_IMAGE_BW_MAX_HEIGHT + 1;
        assert_eq!(tone_map(ImageTones::Gray, small), ToneMap::Keep);
        assert_eq!(tone_map(ImageTones::Gray, large), ToneMap::Keep);
        assert_eq!(tone_map(ImageTones::BwAll, small), ToneMap::Darken);
        assert_eq!(tone_map(ImageTones::BwAll, large), ToneMap::Collapse);
        assert_eq!(tone_map(ImageTones::BwSmall, small), ToneMap::Darken);
        assert_eq!(tone_map(ImageTones::BwSmall, large), ToneMap::Keep);
    }

    #[test]
    fn load_page_image_bands_an_image_the_budget_refuses() {
        extern crate std;
        use crate::book::image::GrayWriter;
        use crate::test_support::MemStorage;

        // Store a 16x8 gray image (all mid-gray) as a .fim, then load it with
        // a budget below its payload: the entry must come back banded, not
        // missing — and carry the gray flag the tone map keeps.
        let mut storage = MemStorage::default();
        let id = ImageId::from_raw(5);
        let mut writer =
            GrayWriter::new(16, 8, 16, &crate::book::image::fim_path("/c", id)).expect("writer");
        for _ in 0..8 {
            writer.push_row(&[128u8; 16], &mut storage).expect("row");
        }
        writer.finish(&mut storage).expect("finish");

        let banded =
            load_page_image("/c", id, ImageTones::Gray, 0, &mut storage).expect("banded fallback");
        assert_eq!(banded.byte_len(), 0, "a banded entry costs no budget");
        assert!(matches!(banded.data(), ImageData::Banded(band) if band.has_gray()));

        // With budget, the same image loads resident.
        let resident = load_page_image("/c", id, ImageTones::Gray, usize::MAX, &mut storage)
            .expect("resident load");
        assert!(matches!(resident.data(), ImageData::Resident(_)));
        assert!(resident.byte_len() > 0);

        // A missing image is neither.
        assert!(load_page_image(
            "/c",
            ImageId::from_raw(99),
            ImageTones::Gray,
            usize::MAX,
            &mut storage
        )
        .is_none());
    }
}
