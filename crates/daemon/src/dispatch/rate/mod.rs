//! The per-connection pace: one token bucket per dispatch state, so a
//! stream that outpaces a human client is answered with a refusal instead
//! of being served without end. The framed door holds one state for the
//! life of its connection, which is exactly the scope a per-connection
//! limit has; the HTTP door opens a fresh state per request, so its own
//! semaphore stays the bulkhead there.
//!
//! The bucket is plain arithmetic on an injected clock, so the tests pin
//! the refill without sleeping.

use std::time::Instant;

/// The burst a connection may spend at once.
pub const RATE_BURST: f64 = 30.0;
/// Tokens per second once the burst is spent.
pub const RATE_PER_SECOND: f64 = 10.0;
/// One session's whole budget across every connection it opens at once:
/// one-shot commands and parallel windows share it, so a flood of short
/// connections cannot reset the per-connection pace by reconnecting.
pub const SESSION_RATE_BURST: f64 = 100.0;
/// Tokens per second refilling the session budget.
pub const SESSION_RATE_PER_SECOND: f64 = 30.0;

/// A token bucket: `RATE_BURST` tokens, refilled at `RATE_PER_SECOND`.
#[derive(Debug)]
pub struct RateGate {
    tokens: f64,
    last_refill: Instant,
    burst: f64,
    per_second: f64,
}

impl Default for RateGate {
    fn default() -> Self {
        Self::with_pace(RATE_BURST, RATE_PER_SECOND)
    }
}

impl RateGate {
    /// A bucket with its own pace: `burst` tokens, `per_second` refills.
    pub fn with_pace(burst: f64, per_second: f64) -> Self {
        Self {
            tokens: burst,
            last_refill: Instant::now(),
            burst,
            per_second,
        }
    }

    /// The session-wide bucket's shape.
    pub fn session() -> Self {
        Self::with_pace(SESSION_RATE_BURST, SESSION_RATE_PER_SECOND)
    }
    /// Whether the real clock admits one more frame.
    pub fn try_acquire(&mut self) -> bool {
        self.try_acquire_at(Instant::now())
    }

    /// Whether `now` admits one more frame: refill first (capped at the
    /// burst), then spend one token if any is there.
    pub fn try_acquire_at(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last_refill);
        self.last_refill = now;
        self.tokens = (self.tokens + elapsed.as_secs_f64() * self.per_second).min(self.burst);
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{RATE_BURST, RateGate};
    use crate::dispatch::{DispatchState, Host};
    use std::time::{Duration, Instant};

    #[test]
    fn the_burst_spends_then_refuses() {
        let mut gate = RateGate::default();
        let start = Instant::now();
        for _ in 0..RATE_BURST as usize {
            assert!(gate.try_acquire_at(start), "the burst is served");
        }
        assert!(!gate.try_acquire_at(start), "the burst is spent");
    }

    #[test]
    fn time_refills_the_bucket_up_to_the_burst_never_past_it() {
        let mut gate = RateGate::default();
        let start = Instant::now();
        for _ in 0..RATE_BURST as usize {
            gate.try_acquire_at(start);
        }
        assert!(!gate.try_acquire_at(start));

        // One second at RATE_PER_SECOND admits exactly ten frames...
        let later = start + Duration::from_secs(1);
        for _ in 0..10 {
            assert!(gate.try_acquire_at(later), "ten refilled tokens");
        }
        assert!(!gate.try_acquire_at(later));

        // ...and a long silence refills to the burst, never past it.
        let much_later = start + Duration::from_secs(3600);
        for _ in 0..RATE_BURST as usize {
            assert!(gate.try_acquire_at(much_later), "the burst, capped");
        }
        assert!(!gate.try_acquire_at(much_later));
    }

    /// Regression (security hunt): the session-wide pace is keyed by
    /// account now, not by device session — exhausting one login's
    /// budget must not be reset by minting a fresh session for the
    /// same account.
    #[test]
    fn a_fresh_login_does_not_reset_the_accounts_pace() {
        let host = Host::new();
        let mut first = DispatchState::new();
        first.set_actor("ses-FIRST00001");
        first.set_user("usr-MEMBER001");
        let mut admitted = 0usize;
        for _ in 0..200 {
            if host.session_admits(&first) {
                admitted += 1;
            }
        }
        assert!(admitted >= 100, "the burst is served: {admitted}");
        assert!(!host.session_admits(&first), "the burst is spent");

        let mut second = DispatchState::new();
        second.set_actor("ses-SECOND0001");
        second.set_user("usr-MEMBER001");
        assert!(
            !host.session_admits(&second),
            "a fresh device session inherits the spent account budget"
        );

        let mut other = DispatchState::new();
        other.set_actor("ses-OTHER00001");
        other.set_user("usr-MEMBER002");
        assert!(
            host.session_admits(&other),
            "a different account keeps its own budget"
        );
    }
}
