//! The background EPUB decode: stepping the builder one slice at a time, and
//! the backed-off retry that survives storage errors instead of dying silently
//! (one transient SD error used to kill the whole build with no retry, no log,
//! and no banner).

use ferris_hal::Storage;

use crate::activity::Background;
use crate::book::RestoreTarget;
use crate::doc::structured;

use super::ReaderActivity;

/// Rebuild attempts after the background decode dies on a storage error
/// before giving up for the session. Paired with the exponential backoff
/// (1, 2, 4, 8, 16 dwell heartbeats ≈ 10s each), the card gets ~5 minutes
/// to recover. The budget resets whenever the decode makes forward progress,
/// so only a *persistent* stall at one spot exhausts it.
const DECODE_RETRIES: u8 = 5;

/// See [`ReaderActivity::decode_retry`].
pub(super) struct DecodeRetry {
    /// Dwell heartbeats left before the next rebuild attempt.
    pub(super) ticks_left: u8,
    /// Attempts made since the decode last moved forward.
    pub(super) attempts: u8,
    /// `Builder::progress().0` when the error hit. A later error at a higher
    /// value is a *new* stall and restarts the attempt budget.
    stalled_at: usize,
    /// Backoff elapsed: the next background slice rebuilds the decoder.
    pub(super) due: bool,
}

impl DecodeRetry {
    /// Arm the backoff for a decode death at `stalled_at`. A death at the same
    /// progress as `prior` continues its attempt budget (the stall persists);
    /// further progress means a fresh stall.
    fn arm(prior: Option<&DecodeRetry>, stalled_at: usize) -> Self {
        let attempts = match prior {
            Some(prior) if prior.stalled_at == stalled_at => prior.attempts,
            _ => 0,
        };
        DecodeRetry {
            // 1, 2, 4, 8, 16 heartbeats (~10s each); exhausted() stops the
            // clock at the cap, so the shift never exceeds 4.
            ticks_left: 1 << attempts.min(4),
            attempts,
            stalled_at,
            due: false,
        }
    }

    /// One dwell heartbeat: count the backoff down until the rebuild is due.
    /// Holds once due (the rebuild is waiting on a background slice) and once
    /// exhausted (the session has given up).
    pub(super) fn tick(&mut self) {
        if self.due || self.exhausted() {
            return;
        }
        self.ticks_left = self.ticks_left.saturating_sub(1);
        self.due = self.ticks_left == 0;
    }

    /// Out of attempts: stop rebuilding, show the stopped banner.
    pub(super) fn exhausted(&self) -> bool {
        self.attempts >= DECODE_RETRIES
    }
}

impl ReaderActivity {
    /// One background slice of the EPUB decode: step the builder, land any
    /// pending restore the new content makes reachable, keep the progress
    /// banner moving, and — on a decode death — keep the already-cached prefix
    /// readable while arming the backed-off rebuild. When the decode finishes,
    /// the page-map build starts (nothing else triggers it once decoding is
    /// done). Called by [`run_background`] exactly while a build exists.
    ///
    /// [`run_background`]: crate::activity::Activity::run_background
    pub(super) fn apply_decode_step(
        &mut self,
        result: Result<crate::book::Step, crate::book::EpubError>,
        done_before: usize,
        done_after: usize,
        storage: &mut dyn Storage,
    ) -> Background {
        crate::profile_scope!("decode.apply");
        let step = match result {
            Ok(step) => step,
            Err(error) => {
                // Decode failed mid-book (a storage error, out of heap):
                // keep the already-cached prefix readable — landing an
                // open still waiting on first content — and schedule a
                // backed-off rebuild instead of dying silently.
                self.last_decode_error = Some(epub_error_name(&error));
                self.fail_stamp = (
                    crate::book::last_big_alloc_site(),
                    crate::book::last_big_alloc_size(),
                );
                self.build = None;
                // Re-arm the idle pass (visible-image sync + prefetch):
                // however this death resolves, the next quiet slice must
                // reload anything loadable rather than idle on a box.
                self.prefetched_at = None;
                self.schedule_decode_retry(done_before);
                let _ = self.land_first_content(storage);
                // Repaint unconditionally: the "Decoding N%" banner just
                // became the retry (or stopped) banner.
                return Background {
                    repaint: true,
                    more: false,
                };
            }
        };
        if done_after != done_before {
            // Forward progress: the stall (if any) is over — a future
            // error starts a fresh backoff budget.
            self.decode_retry = None;
        }
        // Decode *silently*: the frontier grows in the cache, but the page is
        // not repainted as it fills, so it never visibly streams in on the
        // e-ink panel (and rapid repaints can't hold up input). New content is
        // picked up on the next page turn instead.
        let mut repaint = false;
        // A pending legacy flat place becomes translatable as the prefix
        // grows — re-try on each completed section, before the resume
        // attempt below can use the result.
        if done_after != done_before {
            self.retranslate_pending(storage);
        }
        // Restore-across-a-decode: the moment the saved place's content is
        // reachable, slide onto it. Only attempted when new content actually
        // appeared, and it re-lays a single page (see `try_resume_pending`).
        if step.revealed || step.finished {
            repaint |= self.try_resume_pending(storage);
            // A cold open parks on an empty page until its first content
            // decodes (#48) — land on it now. After the exact-place attempt
            // above, so a restore that just landed is never overridden.
            repaint |= self.land_first_content(storage);
        }
        // A completed section may have grown a page beyond the old decoded
        // edge. Pick it up now: otherwise `at_end` stays stale and the first
        // page wears "Decoding N%" until the whole book finishes even though
        // Next is already readable.
        if done_after != done_before && !step.finished {
            if self.pending_resume.is_none() {
                if let Some(pager) = self.body.pager_mut() {
                    if pager.at_end() {
                        repaint |= pager.refresh_tail(storage);
                    }
                }
            }
            // Keep a real wait visibly moving: either the saved place has not
            // landed, or the refreshed cache still has no following page.
            repaint |= self.pending_resume.is_some()
                || self.body.pager().is_some_and(|pager| pager.at_end());
        }
        // Within the awaited section, the restore banner's percentage is
        // byte-granular — repaint when its displayed 5% bucket moves, so
        // the number visibly climbs instead of sitting at its first value
        // for the section's whole decode.
        if self.pending_resume.is_some() && !step.finished {
            if let Some(build) = &self.build {
                let (consumed, size) = build.section_progress();
                let bucket = (consumed.saturating_mul(20)).checked_div(size).unwrap_or(0) as u8;
                if self.restore_bucket_shown != Some(bucket) {
                    self.restore_bucket_shown = Some(bucket);
                    repaint = true;
                }
            }
        }
        if step.finished {
            self.build = None;
            self.prefetched_at = None; // re-arm the idle sync + prefetch
                                       // Decode is complete: the restore is resolved either way (it
                                       // landed on the place above, or the place is gone). If nothing was
                                       // pending, refresh the last page once so it fills out and the
                                       // "· Decoding… ·" marker flips to "· End ·".
            let refresh_tail = self.pending_resume.is_none();
            self.pending_resume = None;
            if refresh_tail {
                if let Some(pager) = self.body.pager_mut() {
                    if pager.at_end() {
                        pager.refresh_tail(storage);
                        repaint = true;
                    }
                }
            }
            self.ensure_map_build(storage);
        }
        // Keep the visible page's pictures current every slice: a page can
        // show before its images finish decoding (the placeholder box), and
        // the moment the pixels land the page deserves a repaint.
        repaint |= self.sync_page_images(storage);
        self.refresh_reading_progress();
        Background {
            repaint,
            more: self.build.is_some() || self.map_build.is_some(),
        }
    }

    /// Rebuild the decoder after a backed-off storage error. `open_epub`
    /// resumes from the on-card marker and decodes nothing itself, so the
    /// attempt costs an archive walk; a pending restore's place steers the
    /// rebuilt schedule exactly like the original open. A failed rebuild
    /// re-arms the backoff (or exhausts the budget and leaves the stopped
    /// banner showing). Returns whether the visible page changed (the retry
    /// banner cleared, a missing picture filled in).
    pub(super) fn resume_decode(
        &mut self,
        storage: &mut dyn Storage,
        pool: &mut crate::book::InflatePool,
    ) -> bool {
        let Some(retry) = &mut self.decode_retry else {
            return false;
        };
        retry.due = false;
        retry.attempts += 1;
        let stalled_at = retry.stalled_at;
        if self.image_dir.is_none() {
            self.decode_retry = None; // not an EPUB: nothing to rebuild
            return false;
        }
        let target = self
            .pending_resume
            .and_then(|pos| structured::split_section_position(pos.block))
            .map(|position| RestoreTarget {
                position,
                mode: self.target_mode,
            });
        // Give the rebuild its heap back: drop every cached image first (the
        // visible ones reload within the decoding cap over the next slices).
        self.page_images.retain(|(_, image)| image.byte_len() == 0);
        self.prefetched_at = None;
        match self.env.open_epub(
            &self.path,
            storage,
            crate::book::OpenOptions {
                cache: if self.settings.disable_cache {
                    crate::book::CachePolicy::Rebuild
                } else {
                    crate::book::CachePolicy::Reuse
                },
                image_width: self.content_width,
                target,
                index_images: false,
                restore_window: crate::book::RestoreWindow::default(),
            },
            pool,
        ) {
            Ok(prepared) => {
                // `None` build = the marker says the book is complete after
                // all. Otherwise keep the retry state: only real forward
                // progress (or completion) clears it, so a stall that
                // reproduces at the same spot keeps consuming the same
                // attempt budget.
                let finished = prepared.build.is_none();
                self.build = prepared.build;
                if finished {
                    self.decode_retry = None;
                    self.ensure_map_build(storage);
                    // No further build slices will run, so any picture the
                    // dead build left as a placeholder must fill in *now* —
                    // this was the frozen-placeholder bug: the book was
                    // complete on card, the page showed an empty box until a
                    // manual turn forced a reload.
                    let _ = self.sync_page_images(storage);
                    self.refresh_reading_progress();
                }
                // Repaint unconditionally: the "Storage hiccup" banner was
                // painted at the death, and the panel holds it forever unless
                // this success repaints (there may be no further natural
                // repaint mid-book — the frozen-banner bug).
                true
            }
            Err(_) => {
                self.schedule_decode_retry(stalled_at);
                false
            }
        }
    }

    /// Reopen a decoder that Contents cooperatively stopped to borrow its
    /// pooled buffers. The marker resumes at the exact cached frontier.
    pub(super) fn resume_after_contents(
        &mut self,
        storage: &mut dyn Storage,
        pool: &mut crate::book::InflatePool,
    ) -> bool {
        if self.image_dir.is_none() {
            return false;
        }
        let target = self
            .pending_resume
            .and_then(|pos| structured::split_section_position(pos.block))
            .map(|position| RestoreTarget {
                position,
                mode: self.target_mode,
            });
        // Contents already bounded visible resident pixels to the decode-safe
        // cap. Keep them so closing the sheet never regresses to placeholders.
        self.prefetched_at = None;
        match self.env.open_epub(
            &self.path,
            storage,
            crate::book::OpenOptions {
                cache: if self.settings.disable_cache {
                    crate::book::CachePolicy::Rebuild
                } else {
                    crate::book::CachePolicy::Reuse
                },
                image_width: self.content_width,
                target,
                index_images: false,
                restore_window: crate::book::RestoreWindow::default(),
            },
            pool,
        ) {
            Ok(prepared) => {
                self.build = prepared.build;
                self.decode_retry = None;
                self.last_decode_error = None;
                if self.build.is_none() {
                    self.ensure_map_build(storage);
                }
                let _ = self.sync_page_images(storage);
                true
            }
            Err(error) => {
                self.last_decode_error = Some(epub_error_name(&error));
                self.fail_stamp = (
                    crate::book::last_big_alloc_site(),
                    crate::book::last_big_alloc_size(),
                );
                self.schedule_decode_retry(0);
                true
            }
        }
    }

    /// Record a decode death at `stalled_at` and arm the exponential backoff
    /// (see [`DecodeRetry::arm`]).
    fn schedule_decode_retry(&mut self, stalled_at: usize) {
        self.decode_retry = Some(DecodeRetry::arm(self.decode_retry.as_ref(), stalled_at));
    }
}

/// The `status` dump's name for a decode error (no_std: no Debug-to-heap).
/// Storage failures funnel through `Zip(Storage(_))` — named apart, because
/// "the card errored" and "the archive is broken" lead to opposite diagnoses.
fn epub_error_name(error: &crate::book::EpubError) -> &'static str {
    use crate::book::ZipError;
    match error {
        crate::book::EpubError::Zip(ZipError::Storage(_)) => "storage",
        crate::book::EpubError::Zip(_) => "zip",
        crate::book::EpubError::Malformed => "malformed",
        crate::book::EpubError::InvalidMimetype => "mimetype",
        crate::book::EpubError::OutOfMemory => "out-of-memory",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::book::{EpubError, ZipError};
    use alloc::vec::Vec;
    use ferris_hal::StorageError;

    #[test]
    fn arm_starts_a_fresh_stall_with_one_heartbeat() {
        let retry = DecodeRetry::arm(None, 7);
        assert_eq!(retry.attempts, 0);
        assert_eq!(retry.ticks_left, 1);
        assert!(!retry.due);
        assert!(!retry.exhausted());
    }

    #[test]
    fn arm_doubles_the_backoff_while_the_same_stall_persists() {
        // Mirror `resume_decode`: each rebuild attempt bumps `attempts`, and a
        // failed rebuild re-arms at the same progress value.
        let mut retry = DecodeRetry::arm(None, 7);
        let mut backoffs = Vec::new();
        while !retry.exhausted() {
            retry.attempts += 1;
            retry = DecodeRetry::arm(Some(&retry), 7);
            backoffs.push(retry.ticks_left);
        }
        // Doubles per attempt, capped at 16 heartbeats, and the budget runs
        // out after DECODE_RETRIES attempts.
        assert_eq!(backoffs, [2, 4, 8, 16, 16]);
    }

    #[test]
    fn arm_after_forward_progress_restarts_the_attempt_budget() {
        let mut retry = DecodeRetry::arm(None, 7);
        retry.attempts += 1;
        let rearmed = DecodeRetry::arm(Some(&retry), 12); // decode moved past 7
        assert_eq!(rearmed.attempts, 0);
        assert_eq!(rearmed.ticks_left, 1);
    }

    #[test]
    fn tick_counts_the_backoff_down_to_due() {
        let mut retry = DecodeRetry::arm(None, 0);
        retry.attempts += 1;
        retry = DecodeRetry::arm(Some(&retry), 0); // two-heartbeat backoff
        retry.tick();
        assert!(!retry.due);
        retry.tick();
        assert!(retry.due);
    }

    #[test]
    fn tick_holds_once_due_until_the_rebuild_runs() {
        let mut retry = DecodeRetry::arm(None, 0);
        retry.tick();
        assert!(retry.due);
        retry.tick(); // no background slice has consumed the due flag yet
        assert!(retry.due);
        assert_eq!(retry.ticks_left, 0);
    }

    #[test]
    fn tick_never_arms_an_exhausted_retry() {
        let mut retry = DecodeRetry::arm(None, 0);
        retry.attempts = DECODE_RETRIES;
        retry.ticks_left = 1;
        retry.tick();
        assert!(!retry.due, "an exhausted retry must stay stopped");
    }

    #[test]
    fn epub_error_name_tells_storage_apart_from_archive_faults() {
        assert_eq!(
            epub_error_name(&EpubError::Zip(ZipError::Storage(StorageError::Io))),
            "storage"
        );
        assert_eq!(epub_error_name(&EpubError::Zip(ZipError::Corrupt)), "zip");
        assert_eq!(epub_error_name(&EpubError::Malformed), "malformed");
        assert_eq!(epub_error_name(&EpubError::InvalidMimetype), "mimetype");
        assert_eq!(epub_error_name(&EpubError::OutOfMemory), "out-of-memory");
    }
}
