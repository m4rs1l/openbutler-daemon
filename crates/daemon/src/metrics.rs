//! The action counters behind `GET /metrics`, rendered as a Prometheus
//! exposition (text format 0.0.4).
//!
//! The registry lives on the host and the dispatcher records every answer
//! through it: both doors run through the dispatcher, so one recording
//! point covers them, and a client never computes a number it is shown.
//! Only catalogued actions are recorded, so a stream of unknown names
//! cannot grow the map.

use std::collections::BTreeMap;
use std::sync::Mutex;

/// Counters keyed by `(action, outcome)`. Sorted keys make the render
/// stable across scrapes.
#[derive(Default)]
pub struct Registry {
    requests: Mutex<BTreeMap<(String, &'static str), u64>>,
}

/// The point-in-time gauges a scrape carries. The caller owns the facts;
/// this module only renders them.
pub struct Gauges {
    /// Whether the host is ready to serve.
    pub ready: bool,
    /// Seconds since the host's own start stamp.
    pub uptime_seconds: i64,
    /// Resident set size of this process, in bytes.
    pub resident_bytes: u64,
    /// Records the log writer dropped because its queue was full — a
    /// loss the log itself cannot report.
    pub log_dropped: u64,
}

impl Registry {
    /// One answer recorded under its action. A name the catalog does not
    /// declare is ignored: the map is bounded by the surface itself.
    pub fn record(&self, action: &str, ok: bool) {
        if !openbutler_protocol::is_known(action) {
            return;
        }
        let outcome = if ok { "success" } else { "failure" };
        let mut requests = self
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *requests.entry((action.to_owned(), outcome)).or_insert(0) += 1;
    }

    /// One counter's current value, for tests and single-number readers.
    pub fn count(&self, action: &str, outcome: &str) -> u64 {
        let requests = self
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        requests
            .get(&(action.to_owned(), outcome))
            .copied()
            .unwrap_or(0)
    }

    /// The exposition body: the gauges first, then one counter family
    /// with a line per `(action, outcome)` pair.
    pub fn render(&self, gauges: &Gauges) -> String {
        let requests = self
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut text = String::new();
        push_gauge(
            &mut text,
            "openbutler_up",
            "Whether the host is ready to serve.",
            i64::from(gauges.ready),
        );
        push_gauge(
            &mut text,
            "openbutler_uptime_seconds",
            "Seconds since the host started.",
            gauges.uptime_seconds,
        );
        push_gauge(
            &mut text,
            "openbutler_process_resident_bytes",
            "Resident set size of this process in bytes.",
            gauges.resident_bytes as i64,
        );
        push_gauge(
            &mut text,
            "openbutler_log_dropped",
            "Log records dropped because the writer queue was full.",
            gauges.log_dropped as i64,
        );
        text.push_str(
            "# HELP openbutler_requests_total Action answers by outcome, through either door.\n",
        );
        text.push_str("# TYPE openbutler_requests_total counter\n");
        for ((action, outcome), count) in requests.iter() {
            text.push_str(&format!(
                "openbutler_requests_total{{action=\"{action}\",outcome=\"{outcome}\"}} {count}\n"
            ));
        }
        text
    }
}

/// One gauge block: HELP, TYPE, then the sample line. Action names are
/// catalog-constrained (`[a-z._-]`), so labels never need escaping.
fn push_gauge(text: &mut String, name: &str, help: &str, value: i64) {
    text.push_str(&format!(
        "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}\n"
    ));
}

#[cfg(test)]
mod tests {
    use super::{Gauges, Registry};

    #[test]
    fn counters_record_by_action_and_outcome() {
        let registry = Registry::default();
        registry.record("status", true);
        registry.record("status", true);
        registry.record("status", false);
        // Not a catalogued name: ignored, so unknown spam cannot grow the map.
        registry.record("definitely.unknown", true);

        assert_eq!(registry.count("status", "success"), 2);
        assert_eq!(registry.count("status", "failure"), 1);
        assert_eq!(registry.count("definitely.unknown", "success"), 0);
    }

    #[test]
    fn the_render_carries_every_family_and_line() {
        let registry = Registry::default();
        registry.record("status", true);
        let text = registry.render(&Gauges {
            ready: true,
            uptime_seconds: 42,
            resident_bytes: 1024,
            log_dropped: 3,
        });

        assert!(text.contains("# TYPE openbutler_up gauge"));
        assert!(text.contains("openbutler_up 1"));
        assert!(text.contains("openbutler_uptime_seconds 42"));
        assert!(text.contains("openbutler_process_resident_bytes 1024"));
        assert!(text.contains("# TYPE openbutler_log_dropped gauge"));
        assert!(text.contains("openbutler_log_dropped 3"), "{text}");
        assert!(text.contains("# TYPE openbutler_requests_total counter"));
        assert!(
            text.contains("openbutler_requests_total{action=\"status\",outcome=\"success\"} 1"),
            "{text}"
        );
        assert!(!text.contains("definitely.unknown"), "{text}");
    }
}
