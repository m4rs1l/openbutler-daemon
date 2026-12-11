//! Atomic sign-in admission: a per-identity failure lock plus a bounded
//! hashing concurrency permit. A permit is completed exactly once by the
//! login operation.
//!
//! Locks and failure counts belong to the identity that earned them:
//! five wrong passwords for one account shut that account's door and
//! nothing else, and a successful sign-in clears only the signer's own
//! counter — never an armed lock and never another identity's history.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Consecutive failures that arm one identity's lock.
pub const MAX_SIGN_IN_FAILURES: u32 = 5;
/// How long one identity's lock holds (milliseconds).
pub const SIGN_IN_LOCK_MS: u64 = 60_000;
/// Maximum password hashes running at once. Host-wide by design: the
/// bound protects the CPU, not any one account.
pub const MAX_CONCURRENT_SIGN_INS: u32 = 4;
/// Failure history kept per identity after its last failure. Older
/// entries drop when the map grows past the cap, so attacker-chosen
/// usernames cannot grow the gate without bound; the hashing permit is
/// what paces entry creation in the first place.
const IDENTITY_RETENTION_MS: u64 = 10 * 60 * 1000;
const MAX_TRACKED_IDENTITIES: usize = 1_024;

/// One identity's sign-in history.
#[derive(Debug, Default, Clone, Copy)]
struct Identity {
    failures: u32,
    locked_until_ms: u64,
    last_failure_ms: u64,
}

#[derive(Debug, Default)]
struct State {
    /// Host-wide hashing slots.
    in_flight: u32,
    identities: HashMap<String, Identity>,
}

impl State {
    fn record_failure(&mut self, identity: &str, now_ms: u64) {
        if self.identities.len() >= MAX_TRACKED_IDENTITIES
            && !self.identities.contains_key(identity)
        {
            self.identities.retain(|_, entry| {
                entry.locked_until_ms > now_ms
                    || now_ms.saturating_sub(entry.last_failure_ms) < IDENTITY_RETENTION_MS
            });
        }
        let entry = self.identities.entry(identity.to_owned()).or_default();
        entry.failures = entry.failures.saturating_add(1);
        entry.last_failure_ms = now_ms;
        if entry.failures >= MAX_SIGN_IN_FAILURES {
            entry.failures = 0;
            entry.locked_until_ms = now_ms.saturating_add(SIGN_IN_LOCK_MS);
        }
    }
}

/// One gate per host, shared by every connection. The identity's lock
/// and counters live in the gate's map; the permit only carries the
/// hashing slot.
#[derive(Debug, Default, Clone)]
pub struct SignInGate {
    state: Arc<Mutex<State>>,
}

/// One admitted login attempt. Dropping an unfinished permit only
/// releases its concurrency slot; it does not count as a password failure.
pub struct SignInPermit {
    gate: SignInGate,
    identity: String,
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
            // Only the signer's own counter: an armed lock is never
            // touched, and another identity's history is out of reach.
            if let Some(entry) = state.identities.get_mut(&self.identity) {
                entry.failures = 0;
            }
        } else if failure {
            state.record_failure(&self.identity, self.now_ms);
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

    /// Atomically checks this identity's lock and reserves a hashing slot.
    pub fn try_begin(&self, identity: &str, now_ms: u64) -> Option<SignInPermit> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let locked = state
            .identities
            .get(identity)
            .is_some_and(|entry| entry.locked_until_ms > now_ms);
        if locked || state.in_flight >= MAX_CONCURRENT_SIGN_INS {
            return None;
        }
        state.in_flight += 1;
        Some(SignInPermit {
            gate: self.clone(),
            identity: identity.to_owned(),
            now_ms,
            finished: false,
        })
    }

    /// Whether this identity's sign-in is shut at `now_ms`.
    pub fn is_locked(&self, identity: &str, now_ms: u64) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .identities
            .get(identity)
            .is_some_and(|entry| entry.locked_until_ms > now_ms)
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
            .map(|_| gate.try_begin("u", 1).expect("permit"))
            .collect();
        assert!(gate.try_begin("u", 1).is_none(), "the next hash must wait");
        drop(permits);
        assert!(
            gate.try_begin("u", 1).is_some(),
            "dropping releases the slot"
        );
    }

    #[test]
    fn five_failed_permits_lock_only_that_identity() {
        let gate = SignInGate::new();
        for _ in 0..MAX_SIGN_IN_FAILURES {
            gate.try_begin("alice", 1).expect("permit").failure();
        }
        assert!(gate.is_locked("alice", 1));
        assert!(!gate.is_locked("bob", 1));
        assert!(
            gate.try_begin("bob", 1).is_some(),
            "bob is not shut out by alice's failures"
        );
        assert!(gate.try_begin("alice", 1).is_none(), "alice is");
    }

    #[test]
    fn a_success_clears_only_its_own_counter_and_keeps_the_slot_count() {
        let gate = SignInGate::new();
        for _ in 0..MAX_SIGN_IN_FAILURES - 1 {
            gate.try_begin("alice", 1).expect("permit").failure();
        }
        // Bob's success clears nothing of alice's: the fifth failure
        // still lands and still locks her.
        gate.try_begin("bob", 1).expect("permit").success();
        gate.try_begin("alice", 1).expect("permit").failure();
        assert!(gate.is_locked("alice", 1), "the fifth failure lands");

        // A success releases exactly its own slot: one frees, the
        // bound on the rest still holds.
        let permits: Vec<_> = (0..MAX_CONCURRENT_SIGN_INS)
            .map(|_| gate.try_begin("carol", 2).expect("permit"))
            .collect();
        let mut remaining = permits.into_iter();
        remaining.next().expect("one permit").success();
        let _held: Vec<_> = remaining.collect();
        let dave = gate.try_begin("dave", 2);
        assert!(dave.is_some(), "one slot freed by the success");
        assert!(
            gate.try_begin("eve", 2).is_none(),
            "the concurrency bound still holds"
        );
    }
}
