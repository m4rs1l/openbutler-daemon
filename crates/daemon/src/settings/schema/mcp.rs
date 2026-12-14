//! Moved from settings/schema.rs by the split (see dispatch-style refactor notes).
use std::collections::BTreeMap;

use serde_json::Value;

use super::SettingsError;
use super::helpers::{is_environment_name, is_header_name, is_mcp_id, string_array};
use crate::shape::as_record;
/// `mcpServers.*.oauth` on an HTTP server: the account authorized
/// this server through OAuth 2.1, and the daemon holds the tokens,
/// injecting a fresh `Authorization` header per turn. Client
/// credentials are environment references, never values — the same
/// rule `env` and `headers` already follow.
#[derive(Debug, Clone, PartialEq)]
pub struct McpOAuthSettings {
    pub client_id_env: Option<String>,
    pub client_secret_env: Option<String>,
    pub scopes: Vec<String>,
}

/// `mcpServers.*.state`: enabled or disabled without deleting the config.
#[derive(Debug, Clone, PartialEq)]
pub enum McpServerState {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<String>,
    },
    Http {
        transport: &'static str,
        url: String,
        headers: BTreeMap<String, String>,
        oauth: Option<McpOAuthSettings>,
    },
}

/// The wire form is one flat object with a `transport` discriminator; the
/// `http` variant carries its own `http`/`sse` value, so the tag cannot be
/// derived and the encoder is written out.
impl serde::Serialize for McpServerState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match self {
            McpServerState::Stdio {
                command,
                args,
                env,
                cwd,
            } => {
                let mut map = serializer.serialize_map(Some(4 + usize::from(cwd.is_some())))?;
                map.serialize_entry("transport", "stdio")?;
                map.serialize_entry("command", command)?;
                map.serialize_entry("args", args)?;
                map.serialize_entry("env", env)?;
                if let Some(cwd) = cwd {
                    map.serialize_entry("cwd", cwd)?;
                }
                map.end()
            }
            McpServerState::Http {
                transport,
                url,
                headers,
                oauth,
            } => {
                let mut map = serializer.serialize_map(Some(3 + usize::from(oauth.is_some())))?;
                map.serialize_entry("transport", transport)?;
                map.serialize_entry("url", url)?;
                map.serialize_entry("headers", headers)?;
                if let Some(oauth) = oauth {
                    let mut block = serde_json::Map::new();
                    if let Some(reference) = &oauth.client_id_env {
                        block.insert("clientIdEnv".to_owned(), Value::String(reference.clone()));
                    }
                    if let Some(reference) = &oauth.client_secret_env {
                        block.insert(
                            "clientSecretEnv".to_owned(),
                            Value::String(reference.clone()),
                        );
                    }
                    block.insert(
                        "scopes".to_owned(),
                        Value::Array(oauth.scopes.iter().cloned().map(Value::String).collect()),
                    );
                    map.serialize_entry("oauth", &Value::Object(block))?;
                }
                map.end()
            }
        }
    }
}

/// Maps names exposed to a server to host environment-variable names. A
/// literal secret in either half is rejected at parse.
fn environment_references(
    value: Option<&Value>,
    where_: &str,
    is_target_name: fn(&str) -> bool,
) -> Result<BTreeMap<String, String>, SettingsError> {
    let Some(value) = value else {
        return Ok(BTreeMap::new());
    };
    let Some(record) = as_record(value) else {
        return Err(SettingsError(format!(
            "{where_} must map names to environment-variable names"
        )));
    };
    let mut out = BTreeMap::new();
    for (key, reference) in record {
        let reference_text = reference.as_str().unwrap_or("");
        if matches!(key.as_str(), "__proto__" | "prototype" | "constructor")
            || !is_target_name(key)
            || !reference.is_string()
            || !is_environment_name(reference_text)
        {
            return Err(SettingsError(format!(
                "{where_}.{key} must name a host environment variable"
            )));
        }
        out.insert(key.clone(), reference_text.to_owned());
    }
    Ok(out)
}

/// The `oauth` block's closed shape: an optional pre-registered
/// client identity by environment reference, plus the scopes the
/// account asks for (empty means the server's own advertised set).
fn parse_oauth_settings(value: &Value, where_: &str) -> Result<McpOAuthSettings, SettingsError> {
    let Some(record) = as_record(value) else {
        return Err(SettingsError(format!("{where_} must be a mapping")));
    };
    let allowed = ["clientIdEnv", "clientSecretEnv", "scopes"];
    for key in record.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(SettingsError(format!(
                "{where_}.{key} is not an oauth setting"
            )));
        }
    }
    let reference = |key: &str| -> Result<Option<String>, SettingsError> {
        match record.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) if is_environment_name(text) => Ok(Some(text.clone())),
            _ => Err(SettingsError(format!(
                "{where_}.{key} must name a host environment variable"
            ))),
        }
    };
    let scopes = match record.get("scopes") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => {
            let scopes = string_array(value, &format!("{where_}.scopes"))?;
            if scopes.iter().any(|scope| scope.trim().is_empty()) {
                return Err(SettingsError(format!(
                    "{where_}.scopes must not contain empty names"
                )));
            }
            scopes
        }
    };
    Ok(McpOAuthSettings {
        client_id_env: reference("clientIdEnv")?,
        client_secret_env: reference("clientSecretEnv")?,
        scopes,
    })
}

pub fn parse_mcp_server_state(raw: &Value, id: &str) -> Result<McpServerState, SettingsError> {
    if !is_mcp_id(id) {
        return Err(SettingsError(format!(
            "mcpServers.{id} has an invalid server id"
        )));
    }
    let Some(record) = as_record(raw) else {
        return Err(SettingsError(format!("mcpServers.{id} must be a mapping")));
    };
    match record.get("transport").and_then(Value::as_str) {
        Some("stdio") => {
            let allowed = ["transport", "command", "args", "env", "cwd"];
            for key in record.keys() {
                if !allowed.contains(&key.as_str()) {
                    return Err(SettingsError(format!(
                        "mcpServers.{id}.{key} is not a stdio setting"
                    )));
                }
            }
            let command = record.get("command").and_then(Value::as_str).unwrap_or("");
            if command.trim().is_empty() {
                return Err(SettingsError(format!(
                    "mcpServers.{id}.command must be a non-empty executable name"
                )));
            }
            let args = record
                .get("args")
                .map(|value| string_array(value, &format!("mcpServers.{id}.args")))
                .transpose()?
                .unwrap_or_default();
            let env = environment_references(
                record.get("env"),
                &format!("mcpServers.{id}.env"),
                is_environment_name,
            )?;
            let cwd = match record.get("cwd") {
                None | Some(Value::Null) => None,
                Some(Value::String(text)) if text.is_empty() => {
                    return Err(SettingsError(format!(
                        "mcpServers.{id}.cwd must be a non-empty path"
                    )));
                }
                Some(Value::String(text)) => Some(text.clone()),
                Some(_) => {
                    return Err(SettingsError(format!(
                        "mcpServers.{id}.cwd must be a non-empty path"
                    )));
                }
            };
            Ok(McpServerState::Stdio {
                command: command.to_owned(),
                args,
                env,
                cwd,
            })
        }
        Some("http") | Some("sse") => {
            let allowed = ["transport", "url", "headers", "oauth"];
            for key in record.keys() {
                if !allowed.contains(&key.as_str()) {
                    return Err(SettingsError(format!(
                        "mcpServers.{id}.{key} is not an HTTP setting"
                    )));
                }
            }
            let Some(url_text) = record.get("url").and_then(Value::as_str) else {
                return Err(SettingsError(format!("mcpServers.{id}.url must be a URL")));
            };
            let Ok(url) = url::Url::parse(url_text) else {
                return Err(SettingsError(format!(
                    "mcpServers.{id}.url must be a valid HTTP or HTTPS URL"
                )));
            };
            if !matches!(url.scheme(), "http" | "https")
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err(SettingsError(format!(
                    "mcpServers.{id}.url must use HTTP(S) and must not contain credentials"
                )));
            }
            let headers = environment_references(
                record.get("headers"),
                &format!("mcpServers.{id}.headers"),
                is_header_name,
            )?;
            let oauth = match record.get("oauth") {
                None | Some(Value::Null) => None,
                Some(value) => Some(parse_oauth_settings(
                    value,
                    &format!("mcpServers.{id}.oauth"),
                )?),
            };
            Ok(McpServerState::Http {
                transport: if record.get("transport").and_then(Value::as_str) == Some("sse") {
                    "sse"
                } else {
                    "http"
                },
                url: url.to_string(),
                headers,
                oauth,
            })
        }
        _ => Err(SettingsError(format!(
            "mcpServers.{id}.transport must be stdio, http, or sse"
        ))),
    }
}
