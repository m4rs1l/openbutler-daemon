//! Atomic sign-in admission: failure lock plus a bounded hashing concurrency
//! permit. A permit is completed exactly once by the login operation.

use std::sync::{Arc, Mutex};

/// Consecutive failures that arm the lock.
pub const MAX_SIGN_IN_FAILURES: u32 = 5;
/// How long the lock holds (milliseconds).
pub const SIGN_IN_LOCK_MS: u64 = 60_000;
/// Maximum password hashes running at once.
pub const MAX_CONCURRENT_SIGN_INS: u32 = 4;

#[derive(Debug, Default, Clone, Copy)]
struct State {
    failures: u32,
    locked_until_ms: u64,
    in_flight: u32,
}

/// One gate per host, shared by every connection.
#[derive(Debug, Default, Clone)]
pub struct SignInGate {
    state: Arc<Mutex<State>>,
}

/// One admitted login attempt. Dropping an unfinished permit only releases
/// its concurrency slot; it does not count as a password failure.
pub struct SignInPermit {
    gate: SignInGate,
    now_ms: u64,
    finished: bool,
}

impl SignInPermit {
    pub fn success(mut self) {
        self.finish(true, false);
    }

    pub fn failure(mut self) {
        self.finish(false, true);
    }

    fn finish(&mut self, success: bool, failure: bool) {
        if self.finished {
            return;
        }
        self.finished = true;
        let mut state = self
            .gate
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.in_flight = state.in_flight.saturating_sub(1);
        if success {
            *state = State::default();
        } else if failure {
            state.failures = state.failures.saturating_add(1);
            if state.failures >= MAX_SIGN_IN_FAILURES {
                state.failures = 0;
                state.locked_until_ms = self.now_ms.saturating_add(SIGN_IN_LOCK_MS);
            }
        }
    }
}

impl Drop for SignInPermit {
    fn drop(&mut self) {
        self.finish(false, false);
    }
}

impl SignInGate {
    /// A fresh gate, open.
    pub fn new() -> Self {
        Self::default()
    }

    /// Atomically checks the lock and reserves a hashing slot.
    pub fn try_begin(&self, now_ms: u64) -> Option<SignInPermit> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.locked_until_ms > now_ms || state.in_flight >= MAX_CONCURRENT_SIGN_INS {
            return None;
        }
        state.in_flight += 1;
        Some(SignInPermit {
            gate: self.clone(),
            now_ms,
            finished: false,
        })
    }

    /// Whether sign-in is shut at `now_ms`.
    pub fn is_locked(&self, now_ms: u64) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .locked_until_ms
            > now_ms
    }

    /// Counts one failed attempt outside the permit API.
    pub fn record_failure(&self, now_ms: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.failures = state.failures.saturating_add(1);
        if state.failures >= MAX_SIGN_IN_FAILURES {
            state.failures = 0;
            state.locked_until_ms = now_ms.saturating_add(SIGN_IN_LOCK_MS);
        }
    }

    /// One accepted sign-in clears the counter and any armed lock.
    pub fn record_success(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *state = State::default();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn concurrent_permits_are_bounded_and_released() {
        let gate = SignInGate::new();
        let permits: Vec<_> = (0..MAX_CONCURRENT_SIGN_INS)
            .map(|_| gate.try_begin(1).expect("permit"))
            .collect();
        assert!(gate.try_begin(1).is_none(), "the next hash must wait");
        drop(permits);
        assert!(gate.try_begin(1).is_some(), "dropping releases the slot");
    }

    #[test]
    fn five_failed_permits_lock_atomically() {
        let gate = SignInGate::new();
        for _ in 0..MAX_SIGN_IN_FAILURES {
            gate.try_begin(1).expect("permit").failure();
        }
        assert!(gate.is_locked(1));
        assert!(gate.try_begin(1).is_none());
    }
}
