//! `auto_review.approve`: the denials auto-review recorded, and the one-shot
//! retry a user grants from that list.
//!
//! The screen is composed here — the numbering the user types back, the table,
//! the empty note and the sentence each approval answers with — so a client
//! prints and decides nothing. Source: `cli-main.ts` `runApprove` (L599-640).

use std::path::Path;

use chrono::TimeZone;
use openbutler_protocol::DaemonRequest;
use serde_json::{Value, json};

use super::{DispatchState, Host};
use crate::auto_review::approvals;
use crate::shape::{screen_line, section_line, table_lines};

/// The caller's denial scope: `None` (unrestricted) for the empty
/// machine account and for a `sessions.any` holder, `Some(user)`
/// otherwise — a member lists and approves only its own denials,
/// and the index it types counts inside that scoped list.
fn caller_scope(state: &DispatchState) -> Option<String> {
    let user = state.user();
    if user.is_empty() || state.allows(openbutler_protocol::Capability::SessionsAny.as_str()) {
        None
    } else {
        Some(user.to_owned())
    }
}

/// `auto_review.approve` — `{index?}` in, the finished screen out.
pub fn manage(
    _host: &Host,
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> Result<Value, String> {
    let payload: openbutler_protocol::payloads::integrations::AutoReviewApprovePayload =
        request.parse().map_err(|error| error.to_string())?;
    let scope = caller_scope(state);
    let index = payload.index;
    match index {
        None => Ok(list_lines(data_dir, scope.as_deref())),
        Some(index) => {
            let denial = approvals::approve_denial(
                data_dir,
                usize::try_from(index).unwrap_or(1),
                scope.as_deref(),
            )?;
            Ok(json!({
                "lines": [screen_line(
                    "success",
                    format!(
                        "Approved `{}` for one retry. Run the same action again; the approval is used up by that run.",
                        denial.tool
                    ),
                )],
            }))
        }
    }
}

fn list_lines(data_dir: &Path, account: Option<&str>) -> Value {
    let denials = approvals::list_denials(data_dir, account);
    if denials.is_empty() {
        // The source's own empty sentence (cli-main.ts L605).
        return json!({ "lines": [screen_line("info", "No recent auto-review denials.")] });
    }
    let rows: Vec<Vec<String>> = denials
        .iter()
        .enumerate()
        .map(|(position, denial)| {
            vec![
                (position + 1).to_string(),
                denial.tool.clone(),
                when(denial.denied_at_ms),
                short(&denial.reason, 90),
            ]
        })
        .collect();
    let mut lines = vec![section_line("Recent auto-review denials")];
    lines.extend(table_lines(&["#", "TOOL", "WHEN", "REASON"], &rows));
    lines.push(screen_line("plain", ""));
    lines.push(screen_line(
        "info",
        "Approve one with `openbutler approve <n>`: it lifts exactly once, for that action in that workspace.",
    ));
    json!({ "lines": lines })
}

/// The source's `timeAgo` stand-in: an absolute local stamp, which never
/// drifts and needs no clock arithmetic on the client.
fn when(ms: i64) -> String {
    chrono::Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|time| time.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| ms.to_string())
}

fn short(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let clipped: String = text.chars().take(max).collect();
    format!("{clipped}…")
}
