//! Refresh coalescing and ghost-clearing escalation policy.
//!
//! Split out of [`App`](crate::app::App) so the escalation invariant can be
//! reasoned about and tested without driving a panel: it depends only on each
//! request's [`RefreshMode`] and the refresh-frequency period, never on what
//! is on the activity stack.

use ferris_hal::RefreshMode;

/// Merges pending refresh requests and escalates ghosting-prone Fast streaks.
///
/// Two rules:
/// - Stronger pending refreshes are never downgraded: Full > Half > Fast.
/// - Fast differential updates accumulate ghosting, so the Nth consecutive
///   *presented, counting* Fast is escalated to a Full flash (the
///   refresh-frequency setting). Counted on presented frames, not requests,
///   so coalesced requests don't inflate the streak.
///
/// Not every Fast counts. A repaint is either *counting* ([`request`](Self::request))
/// or *quiet* ([`request_quiet`](Self::request_quiet)):
/// - **Counting** — a content navigation (an activity change, or a reader page
///   turn) or a stronger-than-Fast flash. It swaps enough of the screen to
///   accrue real ghosting, so it advances the streak.
/// - **Quiet** — an in-place update: a cursor/highlight move, a settings value
///   cycle, the sleep badge, the clock indicator's minute tick. It presents but
///   leaves the streak untouched; forcing a full-screen flash after N cursor
///   moves would be worse than the trace of ghosting they leave, which the next
///   real navigation clears anyway.
///
/// The flag is OR-merged across a coalescing window: if any counting request
/// joins a quiet one before the frame is presented, the presented Fast counts.
#[derive(Default)]
pub(crate) struct RefreshPolicy {
    /// Consecutive counting Fast refreshes actually presented since the last
    /// ghost-clearing Full/Half.
    fast_streak: u8,
    pending: Option<RefreshMode>,
    /// Whether the pending repaint counts toward the ghost-clearing streak. Set
    /// by [`request`](Self::request), left untouched by
    /// [`request_quiet`](Self::request_quiet), and OR-merged so a counting
    /// request coalesced into a quiet window still counts.
    counts: bool,
    /// The last present ran the grayscale nudge pass, which leaves gray charge
    /// a plain Fast differential can't clear (text over the region ghosts gray
    /// — CrossPoint #2190). Set by [`note_gray_presented`](Self::note_gray_presented);
    /// the next presented Fast is upgraded to the Half scrub, which drives
    /// every pixel to target regardless of residue.
    gray_residue: bool,
}

impl RefreshPolicy {
    /// A *counting* refresh request: a content navigation (activity change or
    /// reader page turn) or a stronger-than-Fast flash. Merges into the pending
    /// refresh keeping the stronger mode, and marks the batch as counting so the
    /// presented Fast advances the ghost streak. `None` requests nothing.
    pub(crate) fn request(&mut self, mode: Option<RefreshMode>) {
        let Some(mode) = mode else { return };
        self.pending = Some(strongest(self.pending, mode));
        self.counts = true;
    }

    /// A *quiet* refresh request: an in-place update (cursor move, settings value
    /// cycle, sleep badge, clock minute tick) that must show but should not
    /// advance the ghost streak. Ensures at least a Fast is pending without
    /// downgrading a stronger one, and never sets the counting flag — so a
    /// counting request coalesced into the same window still wins.
    pub(crate) fn request_quiet(&mut self) {
        self.pending = Some(strongest(self.pending, RefreshMode::Fast));
    }

    /// True if an event since the last [`take`](Self::take) requested a
    /// screen update.
    pub(crate) fn needs_render(&self) -> bool {
        self.pending.is_some()
    }

    /// Record that the present just performed included the grayscale pass —
    /// the next presented Fast (quiet or counting) upgrades to a Half scrub
    /// to clear the gray charge the nudge waveform leaves behind.
    pub(crate) fn note_gray_presented(&mut self) {
        self.gray_residue = true;
    }

    /// Consume the pending refresh and decide the mode to actually present.
    /// Escalates the `updates`-th consecutive counting Fast to a Full flash —
    /// Full, not the Half scrub, because on the X3 only Full's white-baseline
    /// pass neutralizes the charge the Fast turbo waveform builds up. Returns
    /// `None` if nothing was pending. A quiet Fast is presented but exempt: it
    /// neither advances nor resets the streak. `updates` is the
    /// refresh-frequency setting's escalation period
    /// ([`RefreshFrequency::updates`](crate::settings::RefreshFrequency::updates)).
    pub(crate) fn take(&mut self, updates: u8) -> Option<RefreshMode> {
        let mut mode = self.pending.take()?;
        let counts = core::mem::take(&mut self.counts);
        // Gray residue upgrade first: even a quiet Fast over the residue would
        // ghost, and the Half it becomes scrubs — so it legitimately resets the
        // streak below. Full/Half consume the flag too (both clear residue).
        if core::mem::take(&mut self.gray_residue) && mode == RefreshMode::Fast {
            mode = RefreshMode::Half;
            self.fast_streak = 0;
            return Some(mode);
        }
        if mode == RefreshMode::Fast && !counts {
            // A quiet Fast: present it, but leave the streak untouched so a run
            // of cursor moves can never drive a full-screen flash.
            return Some(mode);
        }
        if mode == RefreshMode::Fast {
            self.fast_streak += 1;
            if self.fast_streak >= updates {
                mode = RefreshMode::Full;
            }
        }
        if mode != RefreshMode::Fast {
            self.fast_streak = 0;
        }
        Some(mode)
    }
}

/// The stronger of a pending mode (if any) and a new one: Full > Half > Fast.
fn strongest(pending: Option<RefreshMode>, mode: RefreshMode) -> RefreshMode {
    match pending {
        Some(pending) if strength(pending) >= strength(mode) => pending,
        _ => mode,
    }
}

fn strength(mode: RefreshMode) -> u8 {
    match mode {
        RefreshMode::Fast => 0,
        RefreshMode::Half => 1,
        RefreshMode::Full => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn take_on_empty_policy_is_none() {
        let mut policy = RefreshPolicy::default();
        assert!(!policy.needs_render());
        assert_eq!(policy.take(5), None);
    }

    #[test]
    fn request_reports_needs_render() {
        let mut policy = RefreshPolicy::default();
        policy.request(Some(RefreshMode::Fast));
        assert!(policy.needs_render());
    }

    #[test]
    fn request_none_is_a_no_op() {
        let mut policy = RefreshPolicy::default();
        policy.request(None);
        assert!(!policy.needs_render());
    }

    #[test]
    fn stronger_request_upgrades_pending() {
        let mut policy = RefreshPolicy::default();
        policy.request(Some(RefreshMode::Fast));
        policy.request(Some(RefreshMode::Full));
        assert_eq!(policy.take(5), Some(RefreshMode::Full));
    }

    #[test]
    fn weaker_request_never_downgrades_pending() {
        let mut policy = RefreshPolicy::default();
        policy.request(Some(RefreshMode::Full));
        policy.request(Some(RefreshMode::Fast));
        assert_eq!(policy.take(5), Some(RefreshMode::Full));
    }

    #[test]
    fn take_consumes_the_pending_refresh() {
        let mut policy = RefreshPolicy::default();
        policy.request(Some(RefreshMode::Fast));
        assert_eq!(policy.take(5), Some(RefreshMode::Fast));
        assert_eq!(policy.take(5), None);
    }

    #[test]
    fn nth_consecutive_fast_escalates_to_full_and_resets_streak() {
        let mut policy = RefreshPolicy::default();
        // updates = 3: the third consecutive presented Fast escalates.
        for _ in 0..2 {
            policy.request(Some(RefreshMode::Fast));
            assert_eq!(policy.take(3), Some(RefreshMode::Fast));
        }
        policy.request(Some(RefreshMode::Fast));
        assert_eq!(policy.take(3), Some(RefreshMode::Full));
        // Escalation reset the streak: the next Fast starts a fresh count.
        policy.request(Some(RefreshMode::Fast));
        assert_eq!(policy.take(3), Some(RefreshMode::Fast));
    }

    #[test]
    fn a_half_or_full_refresh_resets_the_fast_streak() {
        let mut policy = RefreshPolicy::default();
        policy.request(Some(RefreshMode::Fast));
        assert_eq!(policy.take(3), Some(RefreshMode::Fast));
        // A Half clears ghosting and resets the streak...
        policy.request(Some(RefreshMode::Half));
        assert_eq!(policy.take(3), Some(RefreshMode::Half));
        // ...so it now takes a full run of `updates` Fasts to escalate again.
        for _ in 0..2 {
            policy.request(Some(RefreshMode::Fast));
            assert_eq!(policy.take(3), Some(RefreshMode::Fast));
        }
        policy.request(Some(RefreshMode::Fast));
        assert_eq!(policy.take(3), Some(RefreshMode::Full));
    }

    #[test]
    fn every_1_escalates_every_fast() {
        let mut policy = RefreshPolicy::default();
        policy.request(Some(RefreshMode::Fast));
        assert_eq!(policy.take(1), Some(RefreshMode::Full));
    }

    #[test]
    fn quiet_fast_presents_without_touching_the_streak() {
        let mut policy = RefreshPolicy::default();
        // Even at the tightest escalation period, a lone quiet Fast stays Fast —
        // a cursor move never becomes a full-screen flash.
        policy.request_quiet();
        assert_eq!(policy.take(1), Some(RefreshMode::Fast));
        policy.request_quiet();
        assert_eq!(policy.take(1), Some(RefreshMode::Fast));
    }

    #[test]
    fn a_run_of_quiet_fasts_never_escalates() {
        let mut policy = RefreshPolicy::default();
        // Cursor moves: however many, they never drive the ghost-clearing flash.
        for _ in 0..50 {
            policy.request_quiet();
            assert_eq!(policy.take(15), Some(RefreshMode::Fast));
        }
    }

    #[test]
    fn quiet_fast_neither_advances_nor_resets_the_streak() {
        let mut policy = RefreshPolicy::default();
        // Two counting Fasts bring the streak to the edge (updates = 3)...
        for _ in 0..2 {
            policy.request(Some(RefreshMode::Fast));
            assert_eq!(policy.take(3), Some(RefreshMode::Fast));
        }
        // ...a quiet Fast in between must not reset it (it would delay ghost
        // clearing) nor advance it (it would trigger the flash itself).
        policy.request_quiet();
        assert_eq!(policy.take(3), Some(RefreshMode::Fast));
        // The next counting Fast is still the third countable one, so it escalates.
        policy.request(Some(RefreshMode::Fast));
        assert_eq!(policy.take(3), Some(RefreshMode::Full));
    }

    #[test]
    fn quiet_never_downgrades_a_pending_counting_refresh() {
        let mut policy = RefreshPolicy::default();
        policy.request(Some(RefreshMode::Full));
        policy.request_quiet();
        assert_eq!(policy.take(5), Some(RefreshMode::Full));
    }

    #[test]
    fn gray_residue_upgrades_the_next_fast_to_half() {
        let mut policy = RefreshPolicy::default();
        policy.note_gray_presented();
        // Even a quiet Fast over the residue would ghost gray: upgraded.
        policy.request_quiet();
        assert_eq!(policy.take(15), Some(RefreshMode::Half));
        // Residue consumed: the following Fast is a plain Fast again.
        policy.request(Some(RefreshMode::Fast));
        assert_eq!(policy.take(15), Some(RefreshMode::Fast));
    }

    #[test]
    fn gray_residue_half_resets_the_fast_streak() {
        let mut policy = RefreshPolicy::default();
        // Two counting Fasts bring the streak to the edge (updates = 3)...
        for _ in 0..2 {
            policy.request(Some(RefreshMode::Fast));
            assert_eq!(policy.take(3), Some(RefreshMode::Fast));
        }
        // ...the residue Half scrubs, so the streak restarts.
        policy.note_gray_presented();
        policy.request(Some(RefreshMode::Fast));
        assert_eq!(policy.take(3), Some(RefreshMode::Half));
        policy.request(Some(RefreshMode::Fast));
        assert_eq!(
            policy.take(3),
            Some(RefreshMode::Fast),
            "the scrub restarted the ghost streak"
        );
    }

    #[test]
    fn gray_residue_is_consumed_by_a_stronger_refresh_too() {
        let mut policy = RefreshPolicy::default();
        policy.note_gray_presented();
        // A Full clears residue by nature; the flag must not linger and
        // upgrade some later Fast.
        policy.request(Some(RefreshMode::Full));
        assert_eq!(policy.take(15), Some(RefreshMode::Full));
        policy.request(Some(RefreshMode::Fast));
        assert_eq!(policy.take(15), Some(RefreshMode::Fast));
    }

    #[test]
    fn a_counting_request_reclaims_a_quiet_pending_for_the_streak() {
        let mut policy = RefreshPolicy::default();
        // A quiet Fast is pending, then a counting Fast coalesces in before
        // presenting: the presented Fast now counts toward the streak.
        policy.request_quiet();
        policy.request(Some(RefreshMode::Fast));
        assert_eq!(policy.take(1), Some(RefreshMode::Full));
    }
}
