//! Landing the saved reading place across a still-running decode: the pending
//! place kept until its content exists, the legacy flat-offset re-translation,
//! and the first-content landing for a cold sliced open (#48).

use ferris_hal::Storage;

use crate::doc::structured;
use crate::doc::Position;

use super::ReaderActivity;

impl ReaderActivity {
    /// Re-translate a pending **legacy flat** place against the decoded prefix.
    /// The rebuild decodes the same content with the same code, so section
    /// lengths reproduce exactly — the flat offset maps to its true section the
    /// moment the prefix grows past it. Called only when a section completed
    /// (the prefix is a handful of `len` calls, not free), and only while the
    /// pending place is still untranslated.
    pub(super) fn retranslate_pending(&mut self, storage: &mut dyn Storage) {
        let Some(pos) = self.pending_resume else {
            return;
        };
        if structured::split_section_position(pos.block).is_some() {
            return; // already section-encoded
        }
        let (Some(dir), Some(marker)) = (self.image_dir.as_deref(), self.marker.as_deref()) else {
            return;
        };
        if let Some(block) = structured::translate_flat(dir, marker, pos.block, storage) {
            self.pending_resume = Some(Position {
                block,
                within: pos.within,
            });
        }
    }

    /// The sliced open can leave the reader on an empty page — a cold cache
    /// decodes its first content in background slices (#48). Once a slice
    /// reveals content, land on it: re-lay the current page, and if that still
    /// shows nothing while a restore is pending, park on the place's section
    /// start (the decoder brings that section in first) so the wait shows real
    /// text. A no-op whenever the visible page already has content; an empty
    /// leading section (an image-only cover) keeps the page empty until a later
    /// slice reveals real text, exactly like the old eager open. Returns
    /// whether content appeared.
    pub(super) fn land_first_content(&mut self, storage: &mut dyn Storage) -> bool {
        let Some(pager) = self.body.pager_mut() else {
            return false;
        };
        if pager.item_count() > 0 {
            return false;
        }
        pager.refresh_tail(storage);
        if pager.item_count() == 0 {
            if let Some(position) = self
                .pending_resume
                .and_then(|pos| structured::split_section_position(pos.block))
            {
                pager.seek(
                    storage,
                    Position {
                        block: structured::section_position(position.section, 0),
                        within: 0,
                    },
                );
            }
        }
        pager.item_count() > 0
    }

    /// While a restore is pending, try to land on the saved place now that more
    /// of the book has decoded. A [`Pager::seek`] to the place succeeds — and
    /// clears the pending place — once pagination finds a complete page (or
    /// the decode finishes on a genuinely short last page); otherwise the
    /// reader is put back on the page it was showing.
    /// `O(1)`: one layout, no re-pagination. Returns whether the visible page
    /// changed.
    ///
    /// [`Pager::seek`]: crate::doc::paginate::Pager::seek
    pub(super) fn try_resume_pending(&mut self, storage: &mut dyn Storage) -> bool {
        let Some(target) = self.pending_resume else {
            return false;
        };
        let Some(pager) = self.body.pager_mut() else {
            return false;
        };
        let showing = pager.position();
        pager.seek(storage, target);
        let complete = !pager.at_end()
            || self
                .build
                .as_ref()
                .is_none_or(|build| build.is_finished() || build.target_fragment_complete());
        if pager.item_count() > 0 && complete {
            self.pending_resume = None; // reached the saved place
            self.pending_decode =
                Some(crate::decoder::DecodeCommand::TargetPageReady { id: self.decode_id });
            return true;
        }
        // The saved offset may no longer sit on a record boundary — the cache
        // was re-decoded by different code since the place was saved (a
        // `CACHE_FORMAT` bump shifts every offset within the section). Once the
        // place's section is fully decoded that verdict is final: snap to the
        // nearest record boundary before it and land there, or — if even that
        // fails (the section decoded to nothing) — give the restore up and stay.
        let section_done = structured::split_section_position(target.block)
            .zip(self.image_dir.as_deref())
            .filter(|(position, _)| {
                self.build
                    .as_ref()
                    .is_none_or(|b| b.is_decoded(position.section))
            });
        if let Some((position, dir)) = section_done {
            self.pending_resume = None; // resolved either way below
            if let Some(block) =
                structured::snap_to_record(dir, position.section, position.local, storage)
            {
                pager.seek(storage, Position { block, within: 0 });
                if pager.item_count() > 0 {
                    return true;
                }
            }
        }
        pager.seek(storage, showing); // keep showing what we had
        false
    }
}
