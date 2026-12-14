use super::discovery::{string_array_field, string_field};
use super::*;

pub(super) fn token_key(account_id: &str, server_id: &str, pending: bool) -> String {
    let provider = if pending {
        format!("oauth-pending-{account_id}-{server_id}")
    } else {
        format!("oauth-{account_id}-{server_id}")
    };
    crate::keys::account::provider_key(&provider, 0)
}

pub(super) fn store_get(data_dir: &Path, key: &str) -> Result<Option<String>, String> {
    crate::keys::backend(data_dir)
        .get(key)
        .map_err(|error| error.to_string())
}

pub(super) fn store_set(data_dir: &Path, key: &str, value: &str) -> Result<(), String> {
    crate::keys::backend(data_dir)
        .set(key, value)
        .map_err(|error| error.to_string())
}

pub(super) fn store_delete(data_dir: &Path, key: &str) -> Result<(), String> {
    crate::keys::backend(data_dir)
        .delete(key)
        .map_err(|error| error.to_string())
}

pub(super) fn resolve_account(
    data_dir: &Path,
    state: &DispatchState,
    named: Option<String>,
) -> Result<String, String> {
    if !state.is_machine_identity()
        && !state.allows(openbutler_protocol::Capability::McpManage.as_str())
    {
        return Err(REMOTE_REFUSAL.to_owned());
    }
    let caller = (!state.user().is_empty()).then_some(state.user());
    crate::settings::mcp::resolve_account(data_dir, caller, named, state.is_machine_identity())
}

/// The named server's URL and OAuth block, or the refusal that names
/// what is wrong with the definition for this flow.
pub(super) fn http_oauth_definition(
    data_dir: &Path,
    account_id: &str,
    server_id: &str,
) -> Result<(String, McpOAuthSettings), String> {
    let servers = crate::settings::mcp::load_account_mcp(data_dir, account_id)?;
    let Some(server) = servers.get(server_id) else {
        return Err(format!("Unknown MCP server \"{server_id}\"."));
    };
    match server {
        crate::settings::schema::McpServerState::Stdio { .. } => Err(format!(
            "MCP server {server_id} is not an HTTP server; OAuth applies only to HTTP servers."
        )),
        crate::settings::schema::McpServerState::Http { url, oauth, .. } => match oauth {
            Some(settings) => Ok((url.clone(), settings.clone())),
            None => Err(format!(
                "MCP server {server_id} has no oauth block; add one to its definition before authorizing."
            )),
        },
    }
}

pub(super) fn env_reference(name: &str) -> Result<String, String> {
    std::env::var(name).map_err(|_| {
        format!("Environment variable {name} is not set; the OAuth client credential cannot be resolved.")
    })
}

pub(super) struct PendingFlow {
    pub(super) verifier: String,
    pub(super) state: String,
    pub(super) issuer: String,
    pub(super) client_id: String,
    pub(super) client_secret: Option<String>,
    pub(super) token_endpoint: String,
    pub(super) auth_method: String,
    pub(super) resource: String,
    pub(super) scopes: Vec<String>,
}

pub(super) fn pending_to_json(pending: &PendingFlow) -> String {
    let mut record = json!({
        "verifier": pending.verifier,
        "state": pending.state,
        "issuer": pending.issuer,
        "client_id": pending.client_id,
        "token_endpoint": pending.token_endpoint,
        "auth_method": pending.auth_method,
        "resource": pending.resource,
        "scopes": pending.scopes,
    });
    if let Some(secret) = &pending.client_secret {
        record["client_secret"] = json!(secret);
    }
    record.to_string()
}

pub(super) fn pending_from_json(raw: &str) -> Result<PendingFlow, String> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|_| "the pending OAuth flow is unreadable; start the flow again".to_owned())?;
    let field = |key: &str| -> Result<String, String> {
        string_field(&value, key)
            .map(ToOwned::to_owned)
            .ok_or_else(|| "the pending OAuth flow is unreadable; start the flow again".to_owned())
    };
    Ok(PendingFlow {
        verifier: field("verifier")?,
        state: field("state")?,
        issuer: field("issuer")?,
        client_id: field("client_id")?,
        client_secret: string_field(&value, "client_secret").map(ToOwned::to_owned),
        token_endpoint: field("token_endpoint")?,
        auth_method: field("auth_method")?,
        resource: field("resource")?,
        scopes: string_array_field(&value, "scopes"),
    })
}

pub(super) struct TokenRecord {
    pub(super) access_token: String,
    pub(super) refresh_token: Option<String>,
    pub(super) expires_at_ms: Option<i64>,
    pub(super) issuer: String,
    pub(super) client_id: String,
    pub(super) client_secret: Option<String>,
    pub(super) auth_method: String,
    pub(super) token_endpoint: String,
    pub(super) resource: String,
}

pub(super) fn token_record_to_json(record: &TokenRecord) -> String {
    let mut value = json!({
        "access_token": record.access_token,
        "issuer": record.issuer,
        "client_id": record.client_id,
        "auth_method": record.auth_method,
        "token_endpoint": record.token_endpoint,
        "resource": record.resource,
    });
    if let Some(refresh) = &record.refresh_token {
        value["refresh_token"] = json!(refresh);
    }
    if let Some(expires) = record.expires_at_ms {
        value["expires_at_ms"] = json!(expires);
    }
    if let Some(secret) = &record.client_secret {
        value["client_secret"] = json!(secret);
    }
    value.to_string()
}

pub(super) fn token_record_from_json(raw: &str) -> Result<TokenRecord, String> {
    let value: Value = serde_json::from_str(raw).map_err(|_| {
        "the stored OAuth token for this server is unreadable; authorize it again".to_owned()
    })?;
    let field = |key: &str| -> Result<String, String> {
        string_field(&value, key)
            .map(ToOwned::to_owned)
            .ok_or_else(|| {
                "the stored OAuth token for this server is unreadable; authorize it again"
                    .to_owned()
            })
    };
    Ok(TokenRecord {
        access_token: field("access_token")?,
        refresh_token: string_field(&value, "refresh_token").map(ToOwned::to_owned),
        expires_at_ms: value.get("expires_at_ms").and_then(Value::as_i64),
        issuer: field("issuer")?,
        client_id: field("client_id")?,
        client_secret: string_field(&value, "client_secret").map(ToOwned::to_owned),
        auth_method: field("auth_method")?,
        token_endpoint: field("token_endpoint")?,
        resource: field("resource")?,
    })
}

pub(super) fn normalized_issuer(raw: &str) -> String {
    raw.trim_end_matches('/').to_owned()
}
