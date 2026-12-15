//! `config.report`: the manager screen's whole state, computed here.
//!
//! Sources (read 2026-11-24): `cli-main.ts` `runConfig` (L169-213) and
//! `showMcpServers` (L380-396), `config-edit.ts` `summarizeProviders`
//! (L50-67) and `readiness` (L94-123), `cli-main.ts` `formatApprovalMode`
//! (L334-338) and `describeReasoningPreference` (L158-167).
//!
//! The daemon answers with decisions — labels, counts, sentences — and the
//! CLI only places them on the page. Payload: none.
//!
//! Deliberate divergences, each one recorded in the CLI's surface doc:
//! 1. The source awaited the catalog download inside the command and died
//!    with it on a cold, offline first run. Dispatch here is synchronous
//!    and never blocks a connection on the network: the report *starts*
//!    the download (`catalogLoading`) and says so; a second run shows the
//!    counts.
//! 2. `openbutler --ask` became `openbutler run` (design ruling), so the
//!    no-default hint names `run`.
//! 3. MCP servers list in sorted id order — our store is a `BTreeMap`; the
//!    source listed YAML insertion order. Provider rows do follow the
//!    stored `providerOrder`, the source's insertion order.
//! 4. The reasoning description names only variants this build can
//!    express (`default`): the adapter layer that maps effort levels onto
//!    provider options is the runtime slice's work, so the
//!    `(this model: …)` suffix is always `default` until it lands. The
//!    stored preference is still shown as stored.

use std::path::Path;

use serde_json::{Value, json};

use super::Host;
use crate::catalog::CatalogStore;
use crate::default_model::provider_is_configured;
use crate::settings::schema::{McpServerState, SettingsStore};
use crate::shape::{kv_line, screen_line, section_line, table_lines};

/// Builds the whole report. `Err` carries a client-visible sentence.
/// The request payload may bound the provider rows (`limit`/`filter` —
/// the `providers list` surface); absent bounds mean the full report,
/// exactly as `config` has always rendered it.
pub fn report(
    host: &Host,
    data_dir: &Path,
    request: &openbutler_protocol::DaemonRequest,
    caller_account: Option<&str>,
) -> Result<Value, String> {
    let bound: openbutler_protocol::payloads::identity::ConfigReportPayload =
        request.parse().map_err(|error| error.to_string())?;
    let settings = host.settings();
    let Some(loaded) = settings.as_ref() else {
        return Err("settings are not loaded".to_owned());
    };
    let store: &SettingsStore = &loaded.store;
    let catalog = host.catalog();
    let catalog_ref = catalog.as_deref();
    let catalog_loaded = catalog_ref.is_some_and(CatalogStore::is_loaded);
    let catalog_loading = if catalog_loaded {
        false
    } else {
        host.warm_catalog()
    };
    // Per-account definitions: the caller's own set, or none for the
    // machine identity (no account, no fallback set).
    let mcp_servers: Vec<Value> = match caller_account {
        Some(account_id) => crate::settings::mcp::load_account_mcp(data_dir, account_id)?
            .iter()
            .map(|(id, server)| {
                let (transport, endpoint) = match server {
                    McpServerState::Stdio { command, args, .. } => (
                        "stdio",
                        std::iter::once(command.clone())
                            .chain(args.iter().cloned())
                            .collect::<Vec<_>>()
                            .join(" "),
                    ),
                    McpServerState::Http { transport, url, .. } => (*transport, url.clone()),
                };
                json!({ "id": id, "transport": transport, "endpoint": endpoint })
            })
            .collect(),
        None => Vec::new(),
    };

    let filter_lc = bound.filter.as_deref().map(str::to_lowercase);
    let mut providers: Vec<Value> = Vec::new();
    let mut providers_total = 0usize;
    for id in &store.provider_order {
        let Some(state) = store.providers.get(id) else {
            continue;
        };
        if let Some(filter) = &filter_lc
            && !id.to_lowercase().contains(filter.as_str())
        {
            continue;
        }
        providers_total += 1;
        if bound
            .limit
            .is_some_and(|limit| providers.len() as u64 >= limit)
        {
            continue;
        }
        let custom = state.npm.is_some() || state.url.is_some();
        // `listCatalogModels(…).filter(canUseTools)` (config-edit.ts L54):
        // a count only when the catalog is in hand and the provider is not
        // custom; `null` says "there is no list to count", never zero.
        let tool_capable_count = if catalog_loaded && !custom {
            let count = catalog_ref
                .and_then(|catalog| catalog.get_provider(id))
                .map(|provider| {
                    // A model counts when `toolCallMode` is `native`; with the
                    // catalog entry in hand that is exactly `tool_call: true`
                    // (registry.ts L943-949).
                    provider
                        .models
                        .values()
                        .filter(|model| model.tool_call == Some(true))
                        .count()
                })
                .unwrap_or(0);
            Some(count)
        } else {
            None
        };
        providers.push(json!({
            "id": id,
            "enabled": state.enabled,
            "keyCount": state.keys.len(),
            "toolCapableCount": tool_capable_count,
            "ready": state.enabled && provider_is_configured(id, Some(state), catalog_ref),
            "custom": custom,
            "url": state.url.clone().unwrap_or_default(),
        }));
    }

    let readiness = readiness(store, catalog_ref, catalog_loaded);

    let mut report = json!({
        "mcpServers": mcp_servers,

        "sandboxMode": store.sandbox_mode.as_str(),
        "approvalPolicy": serde_json::to_value(
            openbutler_protocol::runtime::ApprovalPolicy::from(store.approval_policy)
        )
        .unwrap_or(Value::Null),
        "approvalsReviewer": store.approvals_reviewer.as_str(),
        "hasProviders": !store.providers.is_empty(),
        "catalogLoaded": catalog_loaded,
        "catalogLoading": catalog_loading,
        "providers": providers,
        "providersTotal": providers_total,
        "reasoning": describe_reasoning(store),
        "showReasoning": store.show_reasoning != Some(false),
        "readiness": readiness,
    });
    // The screen, composed here (the source's `runConfig` layout, L169-213):
    // the client prints these lines and makes no decision.
    report["lines"] = Value::Array(render(&report));
    Ok(report)
}

/// The manager screen as finished lines: the MCP block, the two posture rows,
/// the provider table with its default block, then readiness.
fn render(report: &Value) -> Vec<Value> {
    let mut lines: Vec<Value> = Vec::new();

    lines.push(screen_line("plain", ""));
    lines.push(section_line("MCP servers"));
    let mcp = report["mcpServers"].as_array().cloned().unwrap_or_default();
    if mcp.is_empty() {
        lines.push(screen_line("info", "No MCP servers configured."));
    } else {
        let rows: Vec<Vec<String>> = mcp
            .iter()
            .map(|row| {
                vec![
                    row["id"].as_str().unwrap_or("").to_owned(),
                    row["transport"].as_str().unwrap_or("").to_owned(),
                    row["endpoint"].as_str().unwrap_or("").to_owned(),
                ]
            })
            .collect();
        lines.extend(table_lines(&["SERVER", "TRANSPORT", "ENDPOINT"], &rows));
    }
    lines.push(screen_line(
        "info",
        "Manage global servers with openbutler mcp. Credentials are environment-variable references, not saved values.",
    ));
    lines.push(screen_line("plain", ""));

    let workspace = report["defaultWorkspace"]
        .as_str()
        .unwrap_or("(choose when opening OpenButler)");
    lines.push(kv_line("Default workspace", workspace));
    lines.push(kv_line(
        "Sandbox mode",
        sandbox_label(report["sandboxMode"].as_str().unwrap_or("")),
    ));
    lines.push(kv_line(
        "Approval policy",
        &approval_policy_label(&report["approvalPolicy"]),
    ));
    lines.push(kv_line(
        "Approvals reviewer",
        reviewer_label(report["approvalsReviewer"].as_str().unwrap_or("")),
    ));

    if !report["hasProviders"].as_bool().unwrap_or(false) {
        lines.push(screen_line("plain", ""));
        lines.push(section_line("Providers"));
        lines.push(screen_line("plain", ""));
        lines.push(screen_line("warn", "No provider is configured."));
        lines.push(screen_line(
            "info",
            "Add one with: openbutler providers add <provider>",
        ));
        return lines;
    }

    lines.push(screen_line("plain", ""));
    lines.push(section_line("Providers"));
    let providers = report["providers"].as_array().cloned().unwrap_or_default();
    let rows: Vec<Vec<String>> = providers
        .iter()
        .map(|row| {
            let id = row["id"].as_str().unwrap_or("");
            let tools = match row["toolCapableCount"].as_u64() {
                Some(count) => count.to_string(),
                None => "unknown".to_owned(),
            };
            vec![
                id.to_owned(),
                if row["enabled"].as_bool().unwrap_or(false) {
                    "on"
                } else {
                    "off"
                }
                .to_owned(),
                row["keyCount"].as_u64().unwrap_or(0).to_string(),
                tools,
                if row["custom"].as_bool().unwrap_or(false) {
                    "custom"
                } else {
                    "catalog"
                }
                .to_owned(),
            ]
        })
        .collect();
    lines.extend(table_lines(
        &["PROVIDER", "STATE", "KEYS", "TOOLS", "KIND"],
        &rows,
    ));
    lines.push(screen_line("plain", ""));

    lines.push(kv_line(
        "Reasoning",
        report["reasoning"].as_str().unwrap_or(""),
    ));
    lines.push(kv_line(
        "Show reasoning",
        if report["showReasoning"].as_bool().unwrap_or(false) {
            "on"
        } else {
            "off"
        },
    ));
    lines.push(screen_line("plain", ""));

    if report["readiness"]["ready"].as_bool().unwrap_or(false) {
        lines.push(screen_line("success", "Ready to run."));
    } else if let Some(problems) = report["readiness"]["problems"].as_array() {
        for problem in problems {
            lines.push(screen_line("failure", problem.as_str().unwrap_or("")));
        }
    }
    if let Some(hints) = report["readiness"]["hints"].as_array() {
        for hint in hints {
            lines.push(screen_line("info", hint.as_str().unwrap_or("")));
        }
    }
    if report["catalogLoading"].as_bool().unwrap_or(false)
        && !report["catalogLoaded"].as_bool().unwrap_or(false)
    {
        lines.push(screen_line(
            "info",
            "The catalog is downloading in the background; run this again when it finishes.",
        ));
    }
    lines
}

/// The host seed triple's human labels, composed here from the
/// stored axes; the client renders them as-is. The read-only label
/// states the depth honestly: the gate refuses writes in every home,
/// and an OS-level read-only bound exists only where the execution
/// backend supports one — the container home never claims more than
/// gate-level.
fn sandbox_label(mode: &str) -> &'static str {
    match mode {
        "read-only" => "Read-only (gate-level; bound where the backend supports it)",
        "danger-full-access" => "Danger full access",
        _ => "Workspace write (default)",
    }
}

fn approval_policy_label(policy: &Value) -> String {
    match policy {
        Value::String(text) if text == "never" => "Never".to_owned(),
        Value::String(_) => "On request".to_owned(),
        _ => "Granular".to_owned(),
    }
}

fn reviewer_label(reviewer: &str) -> &'static str {
    match reviewer {
        "auto-review" => "Auto-review",
        _ => "User",
    }
}

/// `describeReasoningPreference` (cli-main.ts L158): the stored preference,
/// with the variant this model actually uses when they differ.
///
/// The variant list this build can express is `default` alone (no adapter
/// layer yet), so the effective variant is always `default`; the stored
/// value is echoed as stored, exactly like the source.
fn describe_reasoning(store: &SettingsStore) -> String {
    normalize_reasoning_variant(store.reasoning.as_deref().unwrap_or("default"))
}

/// `normalizeReasoningVariantId` (registry.ts L739): `auto` was the implicit
/// variant before it became `default`; stored files may still say `auto`.
fn normalize_reasoning_variant(value: &str) -> String {
    if value == "auto" {
        "default".to_owned()
    } else {
        value.to_owned()
    }
}

/// `readiness` (config-edit.ts L94-123): what still stands between this
/// configuration and a working run.
fn readiness(store: &SettingsStore, catalog: Option<&CatalogStore>, catalog_loaded: bool) -> Value {
    let mut problems: Vec<String> = Vec::new();
    let mut hints: Vec<String> = Vec::new();

    let ready_ids: Vec<&String> = store
        .providers
        .iter()
        .filter(|(id, state)| state.enabled && provider_is_configured(id, Some(state), catalog))
        .map(|(id, _)| id)
        .collect();
    if ready_ids.is_empty() {
        problems.push("No LLM provider is enabled with an API key.".to_owned());
        hints.push("Add a provider with: openbutler providers add <provider>".to_owned());
        return json!({ "ready": problems.is_empty(), "problems": problems, "hints": hints });
    }

    let custom_configured = ready_ids.iter().any(|id| {
        store
            .providers
            .get(*id)
            .is_some_and(|state| state.npm.is_some() || state.url.is_some())
    });
    if !catalog_loaded && !custom_configured {
        problems
            .push("The model catalog has not been loaded, so no model can be verified.".to_owned());
        hints.push("Load it: openbutler config  (needs network or a warm cache)".to_owned());
    }

    json!({ "ready": problems.is_empty(), "problems": problems, "hints": hints })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn texts(lines: &[Value]) -> Vec<String> {
        lines
            .iter()
            .map(|line| line["text"].as_str().unwrap().to_owned())
            .collect()
    }

    /// The manager screen is composed here, so its layout is pinned here: the
    /// section bars, the two posture rows, the provider table and the default
    /// block, in the source's order.
    #[test]
    fn the_screen_lays_out_every_line_like_the_source() {
        let report = json!({
            "mcpServers": [
                { "id": "local", "transport": "stdio", "endpoint": "npx -y server-files" }
            ],
            "defaultWorkspace": "C:\\work\\proj",
            "sandboxMode": "workspace-write",
            "approvalPolicy": "on-request",
            "approvalsReviewer": "user",
            "hasProviders": true,
            "catalogLoaded": true,
            "catalogLoading": false,
            "providers": [
                {
                    "id": "mock", "enabled": true, "keyCount": 2,
                    "toolCapableCount": 3, "isDefault": true, "custom": true,
                    "url": "http://127.0.0.1:9/v1", "defaultModel": "test-model"
                },
                {
                    "id": "other", "enabled": false, "keyCount": 0,
                    "toolCapableCount": null, "isDefault": false, "custom": false,
                    "url": "", "defaultModel": ""
                }
            ],
            "default": { "providerId": "mock", "modelId": "test-model", "source": "settings" },
            "reasoning": "default",
            "showReasoning": true,
            "readiness": { "ready": true, "problems": [], "hints": [] }
        });
        let lines = render(&report);
        let got = texts(&lines);
        let tones: Vec<&str> = lines
            .iter()
            .map(|line| line["tone"].as_str().unwrap())
            .collect();

        assert_eq!(got[0], "");
        assert!(got[1].starts_with("\u{2500}\u{2500} MCP servers "));
        assert_eq!(got[1].chars().count(), 57);
        assert_eq!(got[2].trim_end(), "  SERVER  TRANSPORT  ENDPOINT");
        assert!(got[3].starts_with("  \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}  "));
        assert_eq!(
            got[4].trim_end(),
            "  local   stdio      npx -y server-files"
        );
        assert_eq!(
            got[5],
            "Manage global servers with openbutler mcp. Credentials are environment-variable references, not saved values."
        );
        assert_eq!(lines[5]["tone"], json!("info"));
        assert_eq!(got[6], "");
        assert_eq!(got[7], "  Default workspace      C:\\work\\proj");
        assert_eq!(got[8], "  Sandbox mode           Workspace write (default)");
        assert_eq!(got[9], "  Approval policy        On request");
        assert_eq!(got[10], "  Approvals reviewer     User");
        assert_eq!(got[11], "");
        assert!(got[12].starts_with("\u{2500}\u{2500} Providers "));
        assert_eq!(got[13].trim_end(), "  PROVIDER  STATE  KEYS  TOOLS    KIND");
        assert!(
            got[15].trim_end().starts_with("  mock") && got[15].contains("custom"),
            "the mock row: {}",
            got[15]
        );
        assert!(
            got[16].trim_end().starts_with("  other") && got[16].contains("catalog"),
            "the other row: {}",
            got[16]
        );
        assert!(
            !got.iter()
                .any(|line| line.starts_with("  Default ") && !line.contains("workspace")),
            "no default-model row anywhere: {got:?}"
        );
        assert_eq!(got[18], "  Reasoning              default");
        assert_eq!(got[19], "  Show reasoning         on");
        assert_eq!(got[21], "Ready to run.");
        assert_eq!(*tones.last().unwrap(), "success");
    }

    /// An empty machine stops at the setup hint, exactly like the source.
    #[test]
    fn an_empty_machine_stops_at_the_setup_hint() {
        let report = json!({
            "mcpServers": [],
            "defaultWorkspace": null,
            "sandboxMode": "workspace-write",
            "approvalPolicy": "never",
            "approvalsReviewer": "user",
            "hasProviders": false,
            "catalogLoaded": false,
            "catalogLoading": false,
            "providers": [],
            "default": null,
            "reasoning": "default",
            "showReasoning": true,
            "readiness": { "ready": false, "problems": [], "hints": [] }
        });
        let lines = render(&report);
        let got = texts(&lines);
        assert_eq!(got[2], "No MCP servers configured.");
        assert_eq!(
            got[5],
            "  Default workspace      (choose when opening OpenButler)"
        );
        assert_eq!(got[12], "No provider is configured.");
        assert_eq!(got[13], "Add one with: openbutler providers add <provider>");
        assert_eq!(lines[12]["tone"], json!("warn"));
        assert!(!got.iter().any(|line| line.contains("Reasoning")));
    }
}
