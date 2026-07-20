//! The per-page image cache: decoded pixels for the visible page's pictures
//! (plus warmed neighbours), shared under a byte budget so images can never
//! exhaust the device heap, and the tones collapse that lets B&W modes present
//! in a single refresh.

use alloc::vec::Vec;

use ferris_hal::Storage;

use crate::doc::paginate::{LineFragment, PageItem, Pager};
use crate::render::GrayImage;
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

impl ReaderActivity {
    /// The preloaded pixels for image `id` on the visible page, if any.
    pub(super) fn page_image(&self, id: u32) -> Option<&GrayImage> {
        self.page_images
            .iter()
            .find(|(image_id, _)| *image_id == id)
            .map(|(_, image)| image)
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
        let Some(dir) = &self.image_dir else {
            return false;
        };
        let Some(pager) = &self.pager else {
            return false;
        };
        let wanted = page_image_ids(pager);
        if wanted.iter().all(|&id| self.page_image(id).is_some()) {
            // Every visible image is loaded. Keep the warm spares only while
            // storage-idle — during a decode (or its retry) the inflate
            // windows own that heap, exactly as before the prefetch existed.
            if self.build.is_some() || self.decode_retry.is_some() {
                self.page_images.retain(|(id, _)| wanted.contains(id));
            }
            return false;
        }
        // A visible image needs a cold load: give it the whole budget by
        // evicting the off-page spares first (they are RAM-only — the coming
        // load pays the storage walk either way).
        self.page_images.retain(|(id, _)| wanted.contains(id));
        let cap = self.image_bytes_cap();
        let mut budget =
            cap.saturating_sub(self.page_images.iter().map(|(_, i)| i.byte_len()).sum());
        let mut gained = false;
        for id in wanted {
            if self.page_image(id).is_some() {
                continue;
            }
            let Some(mut image) = crate::book::image::load(dir, id, budget, storage) else {
                continue; // not decoded yet, unreadable, or over budget
            };
            apply_tones(self.image_tones, &mut image);
            budget = budget.saturating_sub(image.byte_len());
            if self.page_images.try_reserve(1).is_ok() {
                self.page_images.push((id, image));
                gained = true;
            }
        }
        gained
    }

    /// The background loop owes a prefetch pass: the book is fully decoded and
    /// the visible page's neighbours haven't been warmed since the last page
    /// change. (While decoding, the tight image budget belongs to the visible
    /// page and the heap to the inflate windows — no prefetch.)
    pub(super) fn wants_prefetch(&self) -> bool {
        self.build.is_none()
            // While a decode is stalled on storage errors, don't multiply the
            // sick card's load with peek layouts (their read errors would also
            // mark the pager errored, bricking the visible page).
            && self.decode_retry.is_none()
            && self.image_dir.is_some()
            && self
                .pager
                .as_ref()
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
    pub(super) fn prefetch_neighbor_images(&mut self, storage: &mut dyn Storage) -> bool {
        // Visible page first: any placeholder whose pixels have since become
        // loadable fills in here — the catch-all for every "background went
        // idle with an empty box on screen" path (two distinct ones were
        // found on device; this covers the class).
        let repaint = self.sync_page_images(storage);
        let Some(pager) = &mut self.pager else {
            return repaint;
        };
        // Mark up front: even a partial pass (budget exhausted, images not yet
        // decoded) shouldn't re-run until the page changes again.
        self.prefetched_at = Some(pager.position());
        let mut wanted = Vec::new();
        if pager.next_page(storage) {
            wanted = page_image_ids(pager);
            pager.prev_page(storage);
        }
        if pager.prev_page(storage) {
            for id in page_image_ids(pager) {
                if !wanted.contains(&id) && wanted.try_reserve(1).is_ok() {
                    wanted.push(id);
                }
            }
            pager.next_page(storage);
        }
        let Some(dir) = &self.image_dir else {
            return repaint;
        };
        let cap = self.image_bytes_cap();
        let mut budget =
            cap.saturating_sub(self.page_images.iter().map(|(_, i)| i.byte_len()).sum());
        for id in wanted {
            if self.page_image(id).is_some() {
                continue;
            }
            let Some(mut image) = crate::book::image::load(dir, id, budget, storage) else {
                continue; // not decoded yet, unreadable, or doesn't fit
            };
            apply_tones(self.image_tones, &mut image);
            budget = budget.saturating_sub(image.byte_len());
            if self.page_images.try_reserve(1).is_ok() {
                self.page_images.push((id, image));
            }
        }
        repaint
    }

    /// The shared byte cap for [`page_images`](ReaderActivity::page_images)
    /// right now. A pending decode retry counts as decoding: the rebuilt
    /// builder needs its inflate window back, so the cache must not balloon to
    /// the idle cap in the gap between a death and its rebuild (that
    /// ballooning OOMed the rebuild itself).
    fn image_bytes_cap(&self) -> usize {
        if self.build.is_some() || self.decode_retry.is_some() {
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
        let Some(pager) = self.pager.as_ref() else {
            return false;
        };
        self.image_dir.is_some()
            && !pager.errored()
            && self.backfilled_at != Some(pager.position())
            && page_image_ids(pager)
                .into_iter()
                .any(|id| self.page_image(id).is_none())
    }

    /// Re-decode one image the fragmented cold decode dropped, now that the
    /// build has finished and the heap recovered: pick the first visible image
    /// with no cached `.fim`, decode it from the archive (see
    /// [`backfill_image`](crate::book::backfill_image)), and load its pixels.
    /// Returns whether the page changed (a picture filled in). One image per
    /// call so a big cover never stalls input for long; when the page's images
    /// are all present or attempted, the page is marked done and the loop
    /// moves on.
    pub(super) fn backfill_page_image(&mut self, storage: &mut dyn Storage) -> bool {
        let (Some(dir), Some(pager)) = (self.image_dir.as_deref(), self.pager.as_ref()) else {
            return false;
        };
        let target = page_image_ids(pager).into_iter().find(|&id| {
            self.page_image(id).is_none()
                && !self.backfill_failed.contains(&id)
                && crate::book::image::stored_dims(&crate::book::image::fim_path(dir, id), storage)
                    .is_none()
        });
        let Some(id) = target else {
            // Every visible image is present or already attempted — this page
            // is settled; don't re-check it until it changes.
            self.backfilled_at = self.pager.as_ref().map(|p| p.position());
            return false;
        };
        let outcome = crate::book::backfill_image(
            &self.path,
            dir,
            self.content_width,
            id,
            &mut self.pool,
            storage,
        );
        self.backfill_diag = (id, outcome);
        if outcome != crate::book::Backfill::Ok {
            // Unbackfillable (hash miss, broken image): remember so the loop
            // skips it instead of retrying every slice. Bounded reserve — on
            // OOM just leave it, the position check still ends the page.
            if self.backfill_failed.try_reserve(1).is_ok() {
                self.backfill_failed.push(id);
            } else {
                self.backfilled_at = self.pager.as_ref().map(|p| p.position());
            }
            return false;
        }
        self.sync_page_images(storage)
    }
}

/// Apply the image-tones setting to a freshly loaded image, so the page
/// presents in one refresh (see [`ImageTones`]). Small (equation-sized)
/// images *darken* — their grays are stroke antialiasing, and thresholding
/// erases the light half of every stroke (unreadable on device) — while
/// large figures under "B&W" *threshold*, keeping dithered midtones as
/// black/white texture.
fn apply_tones(tones: ImageTones, image: &mut GrayImage) {
    let small = image.height() <= SMALL_IMAGE_BW_MAX_HEIGHT;
    match tones {
        ImageTones::Gray => {}
        ImageTones::BwAll if small => image.darken_to_bw(),
        ImageTones::BwAll => image.collapse_to_bw(),
        ImageTones::BwSmall if small => image.darken_to_bw(),
        ImageTones::BwSmall => {}
    }
}

/// Every image id the pager's current page shows — block-level figures and
/// inline images alike, deduplicated, in page order.
fn page_image_ids(pager: &Pager) -> Vec<u32> {
    let mut wanted: Vec<u32> = Vec::new();
    let want = |id: u32, wanted: &mut Vec<u32>| {
        if !wanted.contains(&id) && wanted.try_reserve(1).is_ok() {
            wanted.push(id);
        }
    };
    for i in 0..pager.item_count() {
        match pager.item(i) {
            // A block-level figure or own-row image.
            Some(PageItem::Image(image)) => want(image.id, &mut wanted),
            // Inline images flowing within a line need preloading too.
            Some(PageItem::Line { .. }) => {
                for frag in pager.line_fragments(i) {
                    if let LineFragment::Image(image) = frag {
                        want(image.id, &mut wanted);
                    }
                }
            }
            _ => {}
        }
    }
    wanted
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
}
