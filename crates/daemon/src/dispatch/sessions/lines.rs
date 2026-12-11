//! Picker and search screens, composed here.

use openbutler_protocol::screen::Tone;
use openbutler_protocol::session::SessionSummary;
use openbutler_protocol::{ScreenLine, SessionSearchMatch};

/// The search screen: a header, one line per hit, and a footer naming the
/// keywords actually used. Composed here so no client decides what a row
/// says — the same rule the picker follows.
pub(crate) fn session_search_lines(
    query: &str,
    matches: &[SessionSearchMatch],
    total: i64,
    terms: &[String],
    dropped: &[String],
    truncated: bool,
    elapsed_ms: u128,
) -> Vec<ScreenLine> {
    if matches.is_empty() {
        return vec![ScreenLine::plain(format!("No matches for \"{query}\"."))];
    }
    let mut tiers: Vec<&str> = Vec::new();
    for row in matches {
        if !tiers.contains(&row.tier.as_str()) {
            tiers.push(row.tier.as_str());
        }
    }
    let noun = if total == 1 { "match" } else { "matches" };
    let mut lines = vec![ScreenLine::plain(format!(
        "Search \"{query}\" · {total} {noun} · {} · {elapsed_ms} ms",
        tiers.join(", ")
    ))];
    for row in matches {
        lines.push(ScreenLine::plain(format!(
            "{}  {}  {:<9}  {}",
            row.session_id, row.entry, row.kind, row.snippet
        )));
    }
    let mut footer = format!("searched {}", terms.join(", "));
    if !dropped.is_empty() {
        footer.push_str(&format!("; dropped {}", dropped.join(", ")));
    }
    if truncated {
        footer.push_str("; more matches exist than shown");
    }
    lines.push(ScreenLine::with(Tone::Info, footer));
    lines
}

/// The picker screen: one line per row — full id first (scripts select by
/// it), then activity, `provider/model` with the running marker, and the
/// title — or the source's empty sentence. Composed here so no client
/// decides what a row says.
pub(crate) fn session_list_lines(sessions: &[SessionSummary]) -> Vec<ScreenLine> {
    if sessions.is_empty() {
        return vec![ScreenLine::plain("No sessions.")];
    }
    sessions
        .iter()
        .map(|session| {
            let running = if session.running == Some(true) {
                " [running]"
            } else {
                ""
            };
            ScreenLine::plain(format!(
                "{}  {}  {}/{}{running}  {}",
                session.id,
                session.updated_at,
                session.provider_id,
                session.model_id,
                session.title
            ))
        })
        .collect()
}
