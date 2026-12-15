//! `openbutler mcp`: per-account MCP server definitions, composed on
//! the host.
//!
//! Storage is one file per account (`accounts/<id>/mcp.yaml`) in the
//! settings schema's own mapping shape, validated by the schema's
//! parser (`parse_mcp_server_state`) — one authority for the
//! document's shape, wherever it lives. The legacy global
//! `mcpServers` key in settings.yaml is migrated at boot
//! (`migrate_global_mcp`) and dropped on the next save.
//!
//! Writes are trusted-local only: a server definition is a command
//! the host spawns on its own machine, so installing or removing one
//! over a remote token — or any scoped account, even on the local
//! pipe — would grant process execution the source never granted
//! remotely. Per-account storage does not change that calculus: the
//! trusted local caller names the target account, and reading stays
//! open to the owning account.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::schema::{McpServerState, parse_mcp_server_state};
use super::{load_settings, save_settings};
use crate::store::users::UserStore;

/// The source's id prompt validator: unique, 1-59 letters, digits,
/// underscores or dashes (the pattern is the schema's `is_mcp_id`).
const UNIQUE_ID: &str = "Use a unique id with 1-59 letters, digits, underscores, or dashes.";

/// Writes are owner-scoped: the machine identity writes any
/// account's set; a signed-in account holding the `mcp.manage`
/// capability writes only its own, from anywhere — a definition is a
/// command the host spawns inside the account's sandbox, so the
/// write grant is the capability, never the door. The catalog gate
/// refuses callers without the key before this handler runs; the
/// check here is the defense-in-depth copy.
pub const REMOTE_REFUSAL: &str = "MCP servers are managed on the host machine only.";

/// Servers one account may hold; the cap is refused by name at add.
const MAX_SERVERS_PER_ACCOUNT: usize = 16;

/// The account's own config directory (beside, never inside, the
/// agent-computer tree: removing the sandbox feature must not delete
/// MCP configuration).
fn account_dir(data_dir: &Path, account_id: &str) -> PathBuf {
    data_dir.join("accounts").join(account_id)
}

fn account_file(data_dir: &Path, account_id: &str) -> PathBuf {
    account_dir(data_dir, account_id).join("mcp.yaml")
}

/// Parses one document with the settings contract's scalar rules (the
/// same strict-boolean YAML the loader uses).
fn parse_yaml(text: &str) -> Result<Value, String> {
    serde_saphyr::from_str_with_options(text, serde_saphyr::options! { strict_booleans: true })
        .map_err(|error| error.to_string())
}

fn load_unlocked(
    data_dir: &Path,
    account_id: &str,
) -> Result<BTreeMap<String, McpServerState>, String> {
    let path = account_file(data_dir, account_id);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeMap::new());
        }
        Err(error) => return Err(error.to_string()),
    };
    if text.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    let parsed = parse_yaml(&text)?;
    if parsed.is_null() {
        return Ok(BTreeMap::new());
    }
    let Some(record) = parsed.as_object() else {
        return Err(format!("{} must be a mapping", path.display()));
    };
    let mut out = BTreeMap::new();
    for (id, raw) in record {
        let parsed = parse_mcp_server_state(raw, id).map_err(|error| error.0.clone())?;
        out.insert(id.clone(), parsed);
    }
    Ok(out)
}

/// The account's server set, read under the settings transaction lock.
pub fn load_account_mcp(
    data_dir: &Path,
    account_id: &str,
) -> Result<BTreeMap<String, McpServerState>, String> {
    let _lock = super::transaction::acquire(data_dir, super::transaction::default_wait())
        .map_err(|error| error.to_string())?;
    load_unlocked(data_dir, account_id)
}

fn save_unlocked(
    data_dir: &Path,
    account_id: &str,
    servers: &BTreeMap<String, McpServerState>,
) -> Result<(), String> {
    let dir = account_dir(data_dir, account_id);
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let value = serde_json::to_value(servers).map_err(|error| error.to_string())?;
    let text = serde_saphyr::to_string_with_options(
        &value,
        serde_saphyr::ser_options! {
            indent_step: 2,
            folded_wrap_chars: 120,
        },
    )
    .map_err(|error| error.to_string())?;
    let staging = dir.join("mcp.yaml.tmp");
    std::fs::write(&staging, text).map_err(|error| error.to_string())?;
    std::fs::rename(&staging, account_file(data_dir, account_id)).map_err(|error| error.to_string())
}

/// Writes the account's whole set atomically (staging + rename) under
/// the settings transaction lock.
pub fn save_account_mcp(
    data_dir: &Path,
    account_id: &str,
    servers: &BTreeMap<String, McpServerState>,
) -> Result<(), String> {
    let _lock = super::transaction::acquire(data_dir, super::transaction::default_wait())
        .map_err(|error| error.to_string())?;
    save_unlocked(data_dir, account_id, servers)
}

/// Every server id configured for any account (the provider/MCP
/// namespace check reads the union; unreadable files contribute
/// nothing rather than failing the check).
pub fn all_server_ids(data_dir: &Path) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    let Ok(entries) = std::fs::read_dir(data_dir.join("accounts")) else {
        return ids;
    };
    for entry in entries.flatten() {
        let account_id = entry.file_name().to_string_lossy().into_owned();
        if let Ok(map) = load_unlocked(data_dir, &account_id) {
            ids.extend(map.into_keys());
        }
    }
    ids
}

/// Deletes the account's MCP configuration with the account.
pub fn remove_account_files(data_dir: &Path, account_id: &str) -> Result<(), String> {
    let dir = account_dir(data_dir, account_id);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn username_id(data_dir: &Path, username: &str) -> Result<String, String> {
    UserStore::new(data_dir)
        .id_of(username)
        .map_err(|_| format!("Unknown account \"{username}\"."))
}

/// Resolves the target account for one `mcp.manage` call.
///
/// A scoped caller acts on its own account: naming another account is
/// refused unless the caller is trusted anyway (a local admin acting
/// for the named account is the host operator's own surface). The
/// machine identity has no account of its own and must name one; the
/// wire names accounts by username, the store resolves to the id the
/// files are keyed by.
pub(crate) fn resolve_account(
    data_dir: &Path,
    caller: Option<&str>,
    named: Option<String>,
    trusted: bool,
) -> Result<String, String> {
    match (caller, named) {
        (Some(own), None) => Ok(own.to_owned()),
        (Some(own), Some(name)) => {
            let id = username_id(data_dir, &name)?;
            if id == own || trusted {
                Ok(id)
            } else {
                Err("Cannot manage another account's MCP servers.".to_owned())
            }
        }
        (None, Some(name)) => username_id(data_dir, &name),
        (None, None) => {
            Err("account is required: name the account with --account <username>.".to_owned())
        }
    }
}

/// `mcp.manage`: `{command: "list" | "add" | "remove", account?}`
/// (the envelope already owns `action`, so the payload field carries
/// the other name). `caller_account` is the scoped caller's account
/// id (`None` for the machine identity), `machine` marks the host
/// pipe's own identity, and `has_capability` is the caller's
/// `mcp.manage` holding as the catalog gate computed it.
pub fn manage(
    data_dir: &Path,
    request: &openbutler_protocol::DaemonRequest,
    caller_account: Option<&str>,
    machine: bool,
    has_capability: bool,
) -> Result<Value, String> {
    let payload: openbutler_protocol::payloads::integrations::McpManagePayload =
        request.parse().map_err(|error| error.to_string())?;
    let command = payload.command.as_deref();
    let is_write = matches!(command, Some("add") | Some("remove"));
    if is_write && !machine && !has_capability {
        return Err(REMOTE_REFUSAL.to_owned());
    }
    let account_id = resolve_account(data_dir, caller_account, payload.account, machine)?;
    if is_write && !machine && caller_account != Some(account_id.as_str()) {
        return Err(REMOTE_REFUSAL.to_owned());
    }
    match command {
        None | Some("list") => list(data_dir, &account_id),
        Some("add") => add(data_dir, &account_id, &request.payload),
        Some("remove") => remove(data_dir, &account_id, &request.payload),
        Some(_) => Err("mcp.manage action must be list, add, or remove.".to_owned()),
    }
}

/// The list screen: the section bar, one row per server (stdio shows the
/// command line it runs, HTTP shows its URL), the management hint and a
/// closing blank — every word the source's `showMcpServers` prints.
fn list(data_dir: &Path, account_id: &str) -> Result<Value, String> {
    let servers = load_account_mcp(data_dir, account_id)?;
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut listed: Vec<Value> = Vec::new();
    for (id, server) in &servers {
        let (transport, endpoint) = match server {
            McpServerState::Stdio { command, args, .. } => {
                let mut parts = vec![command.clone()];
                parts.extend(args.iter().cloned());
                ("stdio".to_owned(), parts.join(" "))
            }
            McpServerState::Http { transport, url, .. } => ((*transport).to_owned(), url.clone()),
        };
        rows.push(vec![id.clone(), transport.clone(), endpoint.clone()]);
        listed.push(json!({
            "id": id,
            "transport": transport,
            "endpoint": endpoint,
        }));
    }
    let mut lines = vec![crate::shape::section_line("MCP servers")];
    if rows.is_empty() {
        lines.push(crate::shape::screen_line(
            "info",
            "No MCP servers configured.",
        ));
    } else {
        lines.extend(crate::shape::table_lines(
            &["SERVER", "TRANSPORT", "ENDPOINT"],
            &rows,
        ));
    }
    lines.push(crate::shape::screen_line(
        "info",
        "Manage servers with openbutler daemon mcp. Credentials are environment-variable references, not saved values.",
    ));
    lines.push(crate::shape::screen_line("plain", ""));
    Ok(json!({ "servers": listed, "lines": lines }))
}

/// Adds one server: the id must be unseen in the account's set and the
/// body must survive the schema's own parse, then the account file is
/// rewritten atomically under the settings transaction lock.
fn add(data_dir: &Path, account_id: &str, payload: &Map<String, Value>) -> Result<Value, String> {
    let id = payload
        .get("serverId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "serverId must be a non-empty string.".to_owned())?;
    let server = payload
        .get("server")
        .ok_or_else(|| "server must be a mapping.".to_owned())?;
    let _lock = super::transaction::acquire(data_dir, super::transaction::default_wait())
        .map_err(|error| error.to_string())?;
    let mut servers = load_unlocked(data_dir, account_id)?;
    if servers.len() >= MAX_SERVERS_PER_ACCOUNT {
        return Err(format!(
            "An account holds at most {MAX_SERVERS_PER_ACCOUNT} MCP servers."
        ));
    }
    if servers.contains_key(id) {
        return Err(UNIQUE_ID.to_owned());
    }
    let parsed = parse_mcp_server_state(server, id).map_err(|error| error.0.clone())?;
    servers.insert(id.to_owned(), parsed);
    save_unlocked(data_dir, account_id, &servers)?;
    Ok(json!({
        "id": id,
        "lines": [crate::shape::screen_line(
            "success",
            format!("Saved MCP server {id}. OpenButler will ask before connecting at session start."),
        )],
    }))
}

/// Removes one server; an unknown id is a refusal, not a silent success.
fn remove(
    data_dir: &Path,
    account_id: &str,
    payload: &Map<String, Value>,
) -> Result<Value, String> {
    let id = payload
        .get("serverId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "serverId must be a non-empty string.".to_owned())?;
    let _lock = super::transaction::acquire(data_dir, super::transaction::default_wait())
        .map_err(|error| error.to_string())?;
    let mut servers = load_unlocked(data_dir, account_id)?;
    if servers.remove(id).is_none() {
        return Err(format!("mcpServers.{id} is not configured."));
    }
    save_unlocked(data_dir, account_id, &servers)?;
    Ok(json!({
        "id": id,
        "removed": true,
        "lines": [crate::shape::screen_line("success", format!("Removed MCP server {id}."))],
    }))
}

/// The account's definitions with env/header values resolved from
/// the host's environment (definitions store names only; a missing
/// variable is omitted with a log line, never an empty secret).
///
/// Stdio servers execute inside the account's agent-computer
/// container — the sandbox is their boundary, so with the feature
/// off they are skipped (logged), never spawned on the host. The
/// wrap is argv-shaped here: the sidecar spawns `docker exec`
/// instead of the server command, with resolved env baked into
/// `-e` pairs (visible to the daemon's own user in the host process
/// list — the same trust boundary as the daemon's environment) and
/// the npm cache rooted on the account mount so downloads persist
/// container recreations. HTTP-family servers are remote processes
/// and pass through untouched.
pub fn resolved_definitions(
    data_dir: &Path,
    account_id: &str,
    logger: &crate::logging::Logger,
) -> Result<Vec<openbutler_protocol::sidecar::McpServerDef>, String> {
    let servers = load_account_mcp(data_dir, account_id)?;
    let container_home = crate::sandbox::lifecycle::agent_computer_on(data_dir);
    let sandbox_state =
        crate::settings::sandbox::load_account_sandbox(data_dir, account_id, logger)
            .unwrap_or_default();
    let mut out = Vec::new();
    for (id, server) in servers {
        match server {
            McpServerState::Stdio {
                command,
                args,
                env,
                cwd,
            } => {
                if !container_home {
                    logger.warn(
                        "mcp.server_unavailable",
                        serde_json::json!({"server": id, "reason": "agent-computer-off"})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    );
                    continue;
                }
                let mut resolved_env: Vec<(String, String)> =
                    resolve_refs(&env, logger).into_iter().collect();
                // Restricted egress: the proxy variables ride the
                // same -e channel as every other resolved env.
                if sandbox_state.network == crate::settings::sandbox::SandboxNetworkMode::Restricted
                {
                    for pair in crate::settings::sandbox::proxy_env(account_id) {
                        if let Some((name, value)) = pair.split_once('=')
                            && !resolved_env.iter().any(|(n, _)| n == name)
                        {
                            resolved_env.push((name.to_owned(), value.to_owned()));
                        }
                    }
                }
                if !resolved_env
                    .iter()
                    .any(|(name, _)| name == "npm_config_cache")
                {
                    resolved_env.push((
                        "npm_config_cache".to_owned(),
                        format!("{}/.npm", crate::sandbox::WORKSPACE_TARGET),
                    ));
                }
                let mut wrapped: Vec<String> = vec![
                    "exec".to_owned(),
                    "-i".to_owned(),
                    "-u".to_owned(),
                    "openbutler".to_owned(),
                ];
                for (name, value) in &resolved_env {
                    wrapped.push("-e".to_owned());
                    wrapped.push(format!("{name}={value}"));
                }
                wrapped.push("-w".to_owned());
                wrapped.push(translate_cwd(data_dir, account_id, cwd.as_deref()));
                wrapped.push(crate::sandbox::container_name(account_id));
                wrapped.push(command);
                wrapped.extend(args);
                out.push(openbutler_protocol::sidecar::McpServerDef {
                    id,
                    transport: "stdio".to_owned(),
                    command: Some("docker".to_owned()),
                    args: wrapped,
                    env: BTreeMap::new(),
                    cwd: None,
                    url: None,
                    headers: BTreeMap::new(),
                    oauth: false,
                    relay_session_id: None,
                    relay_url: None,
                    relay_origin: None,
                    relay_workspace_root: None,
                    relay_config_hash: None,
                });
            }
            McpServerState::Http {
                transport,
                url,
                headers,
                oauth,
            } => out.push(openbutler_protocol::sidecar::McpServerDef {
                id,
                transport: transport.to_owned(),
                command: None,
                args: Vec::new(),
                env: BTreeMap::new(),
                cwd: None,
                url: Some(url),
                headers: resolve_refs(&headers, logger),
                oauth: oauth.is_some(),
                relay_session_id: None,
                relay_url: None,
                relay_origin: None,
                relay_workspace_root: None,
                relay_config_hash: None,
            }),
        }
    }
    Ok(out)
}

/// A definition's host working directory, translated onto the
/// container mount: paths under the account tree keep their
/// relative shape below the workspace target; anything else (or
/// none) starts at the mount root.
fn translate_cwd(data_dir: &Path, account_id: &str, cwd: Option<&str>) -> String {
    let target = crate::sandbox::WORKSPACE_TARGET;
    let Some(cwd) = cwd else {
        return target.to_owned();
    };
    let tree = crate::sandbox::lifecycle::account_tree(data_dir).join(account_id);
    let root = crate::sandbox::lifecycle::account_root(&tree);
    match Path::new(cwd).strip_prefix(&root) {
        Ok(relative) if relative.as_os_str().is_empty() => target.to_owned(),
        Ok(relative) => format!(
            "{target}/{}",
            relative.display().to_string().replace('\\', "/")
        ),
        Err(_) => target.to_owned(),
    }
}

fn resolve_refs(
    refs: &BTreeMap<String, String>,
    logger: &crate::logging::Logger,
) -> BTreeMap<String, String> {
    refs.iter()
        .filter_map(|(name, variable)| match std::env::var(variable) {
            Ok(value) => Some((name.clone(), value)),
            Err(_) => {
                logger.warn(
                    "mcp.server_unavailable",
                    serde_json::json!({"server": variable, "reason": "env-var-unset", "name": name})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
                None
            }
        })
        .collect()
}

/// One-time migration of the legacy global `mcpServers` set (the shape
/// settings.yaml carried before definitions became per-account):
/// valid entries move to the single admin account's file when there
/// is exactly one and it has no file yet; every path ends with the
/// legacy key saved away, so the migration runs once. Returns the
/// boot-log sentence when a set moved.
pub fn migrate_global_mcp(data_dir: &Path) -> Result<Option<String>, String> {
    let path = super::settings_path(data_dir);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(None);
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    let doc = parse_yaml(&text)?;
    let Some(raw) = doc.get("mcpServers").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let mut valid: BTreeMap<String, McpServerState> = BTreeMap::new();
    if let Some(record) = raw.as_object() {
        for (id, entry) in record {
            if let Ok(parsed) = parse_mcp_server_state(entry, id) {
                valid.insert(id.clone(), parsed);
            }
        }
    }
    let mut sentence = None;
    if !valid.is_empty() {
        let users = UserStore::new(data_dir)
            .list()
            .map_err(|error| error.to_string())?;
        let admins: Vec<_> = users.iter().filter(|user| user.role == "admin").collect();
        if admins.len() == 1 && !account_file(data_dir, &admins[0].id).exists() {
            save_account_mcp(data_dir, &admins[0].id, &valid)?;
            sentence = Some(format!(
                "migrated {} MCP server(s) to account {} (legacy global set).",
                valid.len(),
                admins[0].username
            ));
        }
    }
    // Drop the legacy key: a load+save rebuilds settings.yaml without
    // it (the parser no longer reads it).
    let mut loaded = load_settings(data_dir).map_err(|error| error.0.clone())?;
    save_settings(data_dir, &mut loaded).map_err(|error| error.0.clone())?;
    Ok(sentence)
}
