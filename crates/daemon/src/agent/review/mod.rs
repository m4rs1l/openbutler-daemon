//! Auto-review over the turn door: one structured decision per step or
//! per call before the owner is asked. `None` everywhere means "ask
//! the owner".

mod single;
mod step;

use std::sync::atomic::{AtomicU64, Ordering};

/// Every review call gets its own id: two reviews in one turn - a step and a
/// single call - would otherwise share one route, and an answer could land on
/// the wrong request.
static REVIEW_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// The id of one review call.
pub(super) fn review_id(session: &str) -> String {
    format!(
        "{session}-rv{}",
        REVIEW_SEQUENCE.fetch_add(1, Ordering::SeqCst)
    )
}

#[cfg(test)]
mod tests {
    use super::review_id;

    #[test]
    fn every_review_call_gets_its_own_id() {
        let first = review_id("ses-CSTDN0000");
        let second = review_id("ses-CSTDN0000");
        assert_ne!(first, second, "two reviews must not share one route");
        assert!(first.starts_with("ses-CSTDN0000-rv"), "{first}");
    }
}
