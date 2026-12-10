//! The reviewer's short memory: the same call, asked twice, is answered once.
//!
//! A turn that lists a directory ten times should not pay for ten reviews. The
//! key is the call's fingerprint (tool, canonical input, workspace) scoped by
//! the account that owns the call — the same identity the approval store
//! uses — so only an *identical* call from the *same account* is reused;
//! nothing is inferred from similarity, and a verdict reached in one
//! account's transcript never answers for another's.
//!
//! Only definitive answers are kept: an `Allow` or a `Deny`. An escalation is
//! never cached, because it means "a human has to decide", and asking the same
//! question again must reach a human again.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::reviewer::Answer;

/// How long a verdict stays valid. Long enough to cover a working turn, short
/// enough that a stale allow cannot outlive the situation it was granted for.
pub const DEFAULT_TTL: Duration = Duration::from_secs(600);
/// How many verdicts are kept; the oldest fall out first.
pub const DEFAULT_CAPACITY: usize = 256;

struct Entry {
    answer: Answer,
    at: Instant,
}

/// The cache key: account first, so a verdict can never cross from
/// one account's turn into another's identical call.
fn scoped_key(account_id: &str, fingerprint: &str) -> String {
    format!("{account_id}\0{fingerprint}")
}

struct Inner {
    entries: HashMap<String, Entry>,
    order: VecDeque<String>,
}

/// The cache itself. The host owns one for the whole process.
pub struct Cache {
    ttl: Duration,
    capacity: usize,
    inner: Mutex<Inner>,
}

impl Cache {
    /// A cache with the shipped defaults.
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_TTL, DEFAULT_CAPACITY)
    }

    /// A cache with explicit limits (the tests use a short TTL).
    pub fn with_limits(ttl: Duration, capacity: usize) -> Self {
        Self {
            ttl,
            capacity: capacity.max(1),
            inner: Mutex::new(Inner {
                entries: HashMap::new(),
                order: VecDeque::new(),
            }),
        }
    }

    /// The verdict for this fingerprint under this account, if one is
    /// still fresh.
    pub fn get(&self, account_id: &str, fingerprint: &str) -> Option<Answer> {
        let key = scoped_key(account_id, fingerprint);
        let mut inner = self.lock();
        let entry = inner.entries.get(&key)?;
        if entry.at.elapsed() >= self.ttl {
            inner.entries.remove(&key);
            inner.order.retain(|existing| existing != &key);
            return None;
        }
        Some(entry.answer.clone())
    }

    /// Remembers a definitive verdict under its account. An
    /// escalation is dropped on the floor.
    pub fn put(&self, account_id: &str, fingerprint: &str, answer: Answer) {
        if answer == Answer::Escalate {
            return;
        }
        let key = scoped_key(account_id, fingerprint);
        let mut inner = self.lock();
        if inner.entries.contains_key(&key) {
            inner.order.retain(|existing| existing != &key);
        }
        while inner.entries.len() >= self.capacity {
            let Some(oldest) = inner.order.pop_front() else {
                break;
            };
            inner.entries.remove(&oldest);
        }
        inner.order.push_back(key.clone());
        inner.entries.insert(
            key,
            Entry {
                answer,
                at: Instant::now(),
            },
        );
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Default for Cache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::Cache;
    use crate::auto_review::reviewer::Answer;
    use std::time::Duration;

    fn allow() -> Answer {
        Answer::Allow
    }

    fn deny() -> Answer {
        Answer::Deny {
            reason: "not this time".to_owned(),
        }
    }

    #[test]
    fn a_verdict_is_reused_until_it_expires() {
        let cache = Cache::with_limits(Duration::from_millis(60), 8);
        cache.put("acct", "fp", allow());
        assert_eq!(cache.get("acct", "fp"), Some(allow()));
        std::thread::sleep(Duration::from_millis(90));
        assert_eq!(
            cache.get("acct", "fp"),
            None,
            "an expired verdict is not reusable"
        );
    }

    #[test]
    fn an_escalation_is_never_remembered() {
        let cache = Cache::with_limits(Duration::from_secs(60), 8);
        cache.put("acct", "fp", Answer::Escalate);
        assert_eq!(cache.get("acct", "fp"), None);
    }

    #[test]
    fn the_oldest_verdict_falls_out_at_capacity() {
        let cache = Cache::with_limits(Duration::from_secs(60), 2);
        cache.put("acct", "a", allow());
        cache.put("acct", "b", deny());
        cache.put("acct", "c", allow());
        assert_eq!(cache.get("acct", "a"), None, "the oldest is evicted");
        assert_eq!(cache.get("acct", "b"), Some(deny()));
        assert_eq!(cache.get("acct", "c"), Some(allow()));
    }

    #[test]
    fn rewriting_a_key_keeps_one_entry() {
        let cache = Cache::with_limits(Duration::from_secs(60), 2);
        cache.put("acct", "a", allow());
        cache.put("acct", "a", deny());
        assert_eq!(cache.get("acct", "a"), Some(deny()));
        // The rewrite must not have left a second slot occupied.
        cache.put("acct", "b", allow());
        assert_eq!(cache.get("acct", "b"), Some(allow()));
    }

    #[test]
    fn a_verdict_never_crosses_accounts() {
        let cache = Cache::with_limits(Duration::from_secs(60), 8);
        cache.put("alice", "fp", allow());
        assert_eq!(cache.get("bob", "fp"), None);
        assert_eq!(cache.get("alice", "fp"), Some(allow()));
    }
}
