use super::*;

/// The capability list, verbatim: adapter ids, descriptions, option
/// shapes — what a client shows before offering a trigger form.
const CAPABILITIES: [&str; 7] = [
    "manual",
    "interval",
    "at",
    "window",
    "daily",
    "filesystem",
    "memory_pressure",
];

/// The seven adapters with their verbatim descriptions and option shapes.
pub(super) fn capabilities() -> Vec<Value> {
    vec![
        json!({
            "adapter": "manual",
            "description": "Run only on an explicit request; no automatic observations.",
            "options": {}
        }),
        json!({
            "adapter": "interval",
            "description": "Run at a recurring fixed period. True periods only, never wall-clock times.",
            "options": { "everySeconds": "integer, 10-31536000" }
        }),
        json!({
            "adapter": "at",
            "description": "Run once at a server-local wall time.",
            "options": { "at": "ISO timestamp, server-local (an explicit offset is converted at creation)" }
        }),
        json!({
            "adapter": "window",
            "description": "Run once at the earliest server-local time in a window; a missed window runs late, never skipped.",
            "options": {
                "from": "server-local ISO timestamp",
                "to": "server-local ISO timestamp, later than from"
            }
        }),
        json!({
            "adapter": "daily",
            "description": "Run at a wall-clock time, optionally on selected weekdays. The never-drifting way to say \"every night at 02:00\".",
            "options": {
                "at": "\"HH:MM\", server-local",
                "days": "optional list of mon,tue,wed,thu,fri,sat,sun; absent means every day"
            }
        }),
        json!({
            "adapter": "filesystem",
            "description": "Observe metadata changes in an explicitly selected file or directory; file content is not collected.",
            "options": {
                "path": "absolute path",
                "recursive": "optional boolean, default true",
                "debounceSeconds": "optional integer, 1-60, default 5"
            }
        }),
        json!({
            "adapter": "memory_pressure",
            "description": "Observe a sustained free-memory threshold only when this schedule is explicitly added.",
            "options": {
                "usedPercent": "integer, 50-99",
                "sampleSeconds": "optional integer, 10-3600, default 30",
                "durationSeconds": "optional integer, 10-86400, default 60"
            }
        }),
    ]
    .into_iter()
    .zip(CAPABILITIES)
    .map(|(entry, adapter)| {
        assert_eq!(
            entry["adapter"], adapter,
            "capability order stays aligned with the contract"
        );
        entry
    })
    .collect()
}
