//! The integrations/leftover family's adoption at the wire: refusals
//! still flow through `handle()` byte for byte after the arms switched
//! to `request.parse()`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{signed_in_state, temp_data_dir};
use openbutler_daemon::dispatch::{self, Host};
use openbutler_protocol::{DaemonRequest, DaemonResponse};

fn refusal(response: DaemonResponse) -> String {
    match response {
        DaemonResponse::Failure { error, .. } => error,
        DaemonResponse::Success { result, .. } => panic!("expected a refusal, got: {result}"),
    }
}

#[test]
fn integration_sentences_survive_typed_parsing() {
    let dir = temp_data_dir("payload-integrations");
    let host = Host::new();
    let mut state = signed_in_state();

    // catalog.listModels: the provider gate answers before the catalog.
    let request = DaemonRequest::new("c-1", "catalog.listModels");
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &request));
    assert_eq!(
        error,
        "provider must be a non-empty string under 128 bytes."
    );

    // notifications.list: the inbox window's limit gate.
    let request =
        DaemonRequest::new("n-1", "notifications.list").with("limit", serde_json::json!("many"));
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &request));
    assert_eq!(error, "limit must be a whole number.");

    // settings.set-policy: the sandbox axis closed set (the successor of
    // the removed permissions.set-mode surface).
    let request = DaemonRequest::new("p-1", "settings.set-policy")
        .with("sandboxMode", serde_json::json!("bogus"));
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &request));
    assert_eq!(
        error,
        "sandboxMode must be read-only, workspace-write, or danger-full-access."
    );

    // schedule.manage: the envelope object gate.
    let request = DaemonRequest::new("s-1", "schedule.manage");
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &request));
    assert_eq!(error, "input must be an object.");

    // mcp.manage: the command set.
    let request =
        DaemonRequest::new("m-1", "mcp.manage").with("command", serde_json::json!("wipe"));
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &request));
    assert_eq!(error, "mcp.manage action must be list, add, or remove.");

    let _ = std::fs::remove_dir_all(&dir);
}
