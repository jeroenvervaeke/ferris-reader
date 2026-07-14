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
///   *presented* Fast is escalated to a Full flash (the C++ firmware's
///   `REFRESH_FREQUENCY` setting). Counted on presented frames, not requests,
///   so coalesced requests don't inflate the streak.
///
/// A repaint can also be *incidental* ([`request_incidental`](Self::request_incidental)):
/// a Fast that redraws a tiny region (the clock indicator's minute tick) and so
/// neither advances nor resets the streak. It ghosts negligibly, and forcing a
/// full-screen flash once a minute while idle would be worse than the trace of
/// ghosting it prevents — real navigation still clears the region on its own
/// schedule.
#[derive(Default)]
pub(crate) struct RefreshPolicy {
    /// Consecutive Fast refreshes actually presented since the last
    /// ghost-clearing Full/Half.
    fast_streak: u8,
    pending: Option<RefreshMode>,
    /// True when `pending` is an incidental Fast (introduced only by
    /// [`request_incidental`](Self::request_incidental) with no real request
    /// coalesced in) — presented as Fast but exempt from the streak.
    incidental: bool,
}

impl RefreshPolicy {
    /// Merge a requested refresh into the pending one, keeping the stronger.
    /// `None` requests nothing (a no-op event). A real request always counts
    /// toward the ghost-clearing streak, so it clears any pending `incidental`
    /// flag.
    pub(crate) fn request(&mut self, mode: Option<RefreshMode>) {
        let Some(mode) = mode else { return };
        self.pending = Some(match self.pending {
            Some(pending) if strength(pending) >= strength(mode) => pending,
            _ => mode,
        });
        self.incidental = false;
    }

    /// Request an *incidental* Fast repaint (a tiny region changed — the clock
    /// minute tick). Only introduces a repaint when nothing is already pending:
    /// it never downgrades a stronger pending refresh, and never overrides a
    /// real request's claim on the streak. See the type docs for why such a
    /// repaint is exempt from the escalation count.
    pub(crate) fn request_incidental(&mut self) {
        if self.pending.is_none() {
            self.pending = Some(RefreshMode::Fast);
            self.incidental = true;
        }
    }

    /// True if an event since the last [`take`](Self::take) requested a
    /// screen update.
    pub(crate) fn needs_render(&self) -> bool {
        self.pending.is_some()
    }

    /// Consume the pending refresh and decide the mode to actually present.
    /// Escalates the `updates`-th consecutive Fast to a Full flash — Full, not
    /// the Half scrub, because on the X3 only Full's white-baseline pass
    /// neutralizes the charge the Fast turbo waveform builds up. Returns `None`
    /// if nothing was pending. An incidental Fast is presented but is exempt:
    /// it neither advances nor resets the streak. `updates` is the
    /// refresh-frequency setting's escalation period
    /// ([`RefreshFrequency::updates`](crate::settings::RefreshFrequency::updates)).
    pub(crate) fn take(&mut self, updates: u8) -> Option<RefreshMode> {
        let mut mode = self.pending.take()?;
        let incidental = core::mem::take(&mut self.incidental);
        if incidental {
            // A tiny-region Fast: present it, but leave the streak untouched so
            // a once-a-minute clock tick can never drive a full-screen flash.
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
    fn incidental_fast_presents_without_touching_the_streak() {
        let mut policy = RefreshPolicy::default();
        // Even at the tightest escalation period, a lone incidental Fast stays
        // Fast — it never becomes a full-screen flash.
        policy.request_incidental();
        assert_eq!(policy.take(1), Some(RefreshMode::Fast));
        policy.request_incidental();
        assert_eq!(policy.take(1), Some(RefreshMode::Fast));
    }

    #[test]
    fn incidental_fast_neither_advances_nor_resets_the_streak() {
        let mut policy = RefreshPolicy::default();
        // Two real Fasts bring the streak to the edge (updates = 3)...
        for _ in 0..2 {
            policy.request(Some(RefreshMode::Fast));
            assert_eq!(policy.take(3), Some(RefreshMode::Fast));
        }
        // ...an incidental Fast in between must not reset it (it would delay
        // ghost clearing) nor advance it (it would trigger the flash itself).
        policy.request_incidental();
        assert_eq!(policy.take(3), Some(RefreshMode::Fast));
        // The next real Fast is still the third countable one, so it escalates.
        policy.request(Some(RefreshMode::Fast));
        assert_eq!(policy.take(3), Some(RefreshMode::Full));
    }

    #[test]
    fn incidental_never_downgrades_a_pending_real_refresh() {
        let mut policy = RefreshPolicy::default();
        policy.request(Some(RefreshMode::Full));
        policy.request_incidental();
        assert_eq!(policy.take(5), Some(RefreshMode::Full));
    }

    #[test]
    fn a_real_request_reclaims_an_incidental_pending_for_the_streak() {
        let mut policy = RefreshPolicy::default();
        // An incidental Fast is pending, then a real Fast coalesces in before
        // presenting: the presented Fast now counts toward the streak.
        policy.request_incidental();
        policy.request(Some(RefreshMode::Fast));
        assert_eq!(policy.take(1), Some(RefreshMode::Full));
    }
}
