//! `oauth.begin` / `oauth.complete`: the authorization-code flow for
//! one HTTP MCP server of one account.
//!
//! The daemon owns the whole dance: it discovers the protected
//! resource metadata and the authorization-server metadata the MCP
//! authorization spec pins, registers a client dynamically (or uses
//! the pre-registered identity the definition names), mints PKCE +
//! state, and hands back the authorization URL. The user approves in
//! a browser and pastes the callback URL into `oauth.complete`,
//! which exchanges the code and stores the token record in the
//! credential store under a synthetic provider id
//! (`oauth-<account>-<server>`, slot 0) — the same store provider
//! keys live in, never in a definition file. Per turn,
//! [`ensure_access_token`] hands the kernel a fresh access token and
//! the `Authorization` header is injected daemon-side, so the
//! sidecar never sees a credential beyond the bearer it must send.
//!
//! Write authority mirrors `mcp.manage` exactly: the machine
//! identity names any account; a scoped caller holding the
//! `mcp.manage` capability acts only on its own account. Starting a
//! flow writes pending state, so both actions are writes.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use openbutler_protocol::DaemonRequest;
use openbutler_protocol::payloads::integrations::{OAuthBeginPayload, OAuthCompletePayload};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use super::{DispatchState, audit_event, failure, success};
use crate::settings::mcp::REMOTE_REFUSAL;
use crate::settings::schema::McpOAuthSettings;
use crate::store::users::UserStore;

/// Nobody listens here: the browser lands on this loopback address,
/// shows an error page, and the user pastes the full URL back to
/// `oauth.complete`. A remote daemon cannot receive the redirect
/// itself, so the paste is the transport by design.
const OAUTH_REDIRECT_URI: &str = "http://127.0.0.1:8319/oauth/callback";

const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

/// A token-endpoint failure with its OAuth error code kept, so the
/// refresh path can tell a dead refresh token (`invalid_grant`, the
/// stored record is dropped) from a transient failure.
struct TokenFailure {
    message: String,
    code: Option<String>,
}

fn http_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| format!("could not build the OAuth HTTP client: {error}"))
}

fn host_is_loopback_literal(host: Option<&str>) -> bool {
    match host {
        None => false,
        Some(host) => {
            host.eq_ignore_ascii_case("localhost")
                || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
        }
    }
}

fn ip_is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_unspecified()
                || v4.is_broadcast())
        }
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            !(v6.is_loopback()
                || v6.is_multicast()
                || v6.is_unspecified()
                || segments[0] & 0xffc0 == 0xfe80
                || segments[0] & 0xfe00 == 0xfc00
                || (segments[0] == 0x2001 && segments[1] == 0x0db8))
        }
    }
}

/// The SSRF guard every URL the daemon fetches on this flow passes:
/// HTTPS, or HTTP only against a literal loopback host when the MCP
/// server itself is loopback (local development). The resolved
/// address must be public unless that same loopback exception holds,
/// so a metadata document cannot bounce the daemon at `169.254.*` or
/// a LAN host. Redirects are never followed (the client is built
/// with `Policy::none()`), so a 3xx is an answer, not a ride.
fn validate_fetch_url(raw: &str, server: &Url) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|_| format!("{raw} is not a valid URL"))?;
    let host = url.host_str().unwrap_or("").to_owned();
    let server_loopback = host_is_loopback_literal(server.host_str());
    match url.scheme() {
        "https" => {}
        "http" if server_loopback && host_is_loopback_literal(Some(&host)) => {}
        _ => {
            return Err(format!(
                "{raw} must use HTTPS (HTTP is only accepted for a loopback authorization server)"
            ));
        }
    }
    if host.is_empty() {
        return Err(format!("{raw} carries no host to fetch"));
    }
    let refusal = format!("{raw} resolves to a non-public address; refusing to fetch it");
    if let Ok(ip) = host.parse::<IpAddr>() {
        if server_loopback && ip.is_loopback() {
            return Ok(url);
        }
        if !ip_is_public(ip) {
            return Err(refusal);
        }
        return Ok(url);
    }
    if host.eq_ignore_ascii_case("localhost") {
        if server_loopback {
            return Ok(url);
        }
        return Err(refusal);
    }
    use std::net::ToSocketAddrs as _;
    let port = url.port_or_known_default().unwrap_or(443);
    let addresses: Vec<IpAddr> = match (host.as_str(), port).to_socket_addrs() {
        Ok(socket) => socket.map(|address| address.ip()).collect(),
        Err(error) => return Err(format!("{raw} does not resolve: {error}")),
    };
    if addresses.is_empty() {
        return Err(format!("{raw} does not resolve to any address"));
    }
    if addresses
        .iter()
        .any(|ip| !ip_is_public(*ip) && !(server_loopback && ip.is_loopback()))
    {
        return Err(refusal);
    }
    Ok(url)
}

/// The `.well-known` candidates for one metadata name, in spec order:
/// the name inserted before the base path first, the bare origin
/// discovery URL second.
fn well_known_candidates(base: &Url, name: &str) -> Vec<String> {
    let origin = base.origin().ascii_serialization();
    let path = base.path();
    let inserted = if path.is_empty() || path == "/" {
        format!("{origin}/.well-known/{name}")
    } else {
        format!("{origin}/.well-known/{name}{path}")
    };
    let bare = format!("{origin}/.well-known/{name}");
    if inserted == bare {
        vec![inserted]
    } else {
        vec![inserted, bare]
    }
}

fn fetch_json(
    client: &reqwest::blocking::Client,
    raw: &str,
    server: &Url,
) -> Result<Value, String> {
    let url = validate_fetch_url(raw, server)?;
    let response = client
        .get(url.clone())
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .map_err(|error| format!("GET {url} failed: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("GET {url} answered HTTP {}", status.as_u16()));
    }
    response
        .json::<Value>()
        .map_err(|error| format!("GET {url} did not answer JSON: {error}"))
}

fn string_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn string_array_field(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// `token_endpoint_auth_methods_supported` preference: a secret the
/// user configured is used with the strongest method the server
/// lists; without one only a public-client (`none`) flow proceeds.
fn choose_auth_method(supported: &[String], has_secret: bool) -> Result<String, String> {
    if has_secret {
        for preferred in ["client_secret_basic", "client_secret_post"] {
            if supported.is_empty() || supported.iter().any(|method| method == preferred) {
                return Ok(preferred.to_owned());
            }
        }
        if supported.iter().any(|method| method == "none") {
            return Ok("none".to_owned());
        }
        return Err(format!(
            "the authorization server offers no supported token endpoint auth method ({})",
            supported.join(", ")
        ));
    }
    if supported.is_empty() || supported.iter().any(|method| method == "none") {
        return Ok("none".to_owned());
    }
    Err(format!(
        "the authorization server requires a client secret (supported: {}); set clientSecretEnv in the server's oauth block",
        supported.join(", ")
    ))
}

fn token_key(account_id: &str, server_id: &str, pending: bool) -> String {
    let provider = if pending {
        format!("oauth-pending-{account_id}-{server_id}")
    } else {
        format!("oauth-{account_id}-{server_id}")
    };
    crate::keys::account::provider_key(&provider, 0)
}

fn store_get(data_dir: &Path, key: &str) -> Result<Option<String>, String> {
    crate::keys::backend(data_dir)
        .get(key)
        .map_err(|error| error.to_string())
}

fn store_set(data_dir: &Path, key: &str, value: &str) -> Result<(), String> {
    crate::keys::backend(data_dir)
        .set(key, value)
        .map_err(|error| error.to_string())
}

fn store_delete(data_dir: &Path, key: &str) -> Result<(), String> {
    crate::keys::backend(data_dir)
        .delete(key)
        .map_err(|error| error.to_string())
}

fn resolve_account(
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
fn http_oauth_definition(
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

fn env_reference(name: &str) -> Result<String, String> {
    std::env::var(name).map_err(|_| {
        format!("Environment variable {name} is not set; the OAuth client credential cannot be resolved.")
    })
}

fn token_post(
    client: &reqwest::blocking::Client,
    endpoint: &Url,
    form: &[(&str, String)],
    auth_method: &str,
    client_id: &str,
    client_secret: Option<&str>,
) -> Result<Value, TokenFailure> {
    let mut fields: Vec<(String, String)> = form
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect();
    let mut request = client
        .post(endpoint.clone())
        .header(reqwest::header::ACCEPT, "application/json");
    match auth_method {
        "client_secret_basic" => {
            let credentials = format!("{client_id}:{}", client_secret.unwrap_or(""));
            let encoded = base64::engine::general_purpose::STANDARD.encode(credentials);
            request = request.header(reqwest::header::AUTHORIZATION, format!("Basic {encoded}"));
            fields.push(("client_id".to_owned(), client_id.to_owned()));
        }
        "client_secret_post" => {
            fields.push(("client_id".to_owned(), client_id.to_owned()));
            fields.push((
                "client_secret".to_owned(),
                client_secret.unwrap_or("").to_owned(),
            ));
        }
        _ => {
            fields.push(("client_id".to_owned(), client_id.to_owned()));
        }
    }
    let response = request.form(&fields).send().map_err(|error| TokenFailure {
        message: format!("POST {endpoint} failed: {error}"),
        code: None,
    })?;
    let status = response.status();
    let body: Value = response.json().unwrap_or(Value::Null);
    if !status.is_success() {
        let code = string_field(&body, "error").map(ToOwned::to_owned);
        let detail = string_field(&body, "error_description")
            .map(|description| format!(": {description}"))
            .unwrap_or_default();
        return Err(TokenFailure {
            message: match &code {
                Some(code) => {
                    format!(
                        "the token endpoint answered HTTP {}: {code}{detail}",
                        status.as_u16()
                    )
                }
                None => format!("the token endpoint answered HTTP {}", status.as_u16()),
            },
            code,
        });
    }
    if !body.is_object() {
        return Err(TokenFailure {
            message: format!("POST {endpoint} did not answer JSON"),
            code: None,
        });
    }
    Ok(body)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn expires_at_ms_grant(body: &Value) -> Option<i64> {
    body.get("expires_in")
        .and_then(Value::as_i64)
        .map(|seconds| now_ms() + seconds.saturating_mul(1000))
}

struct PendingFlow {
    verifier: String,
    state: String,
    issuer: String,
    client_id: String,
    client_secret: Option<String>,
    token_endpoint: String,
    auth_method: String,
    resource: String,
    scopes: Vec<String>,
}

fn pending_to_json(pending: &PendingFlow) -> String {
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

fn pending_from_json(raw: &str) -> Result<PendingFlow, String> {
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

struct TokenRecord {
    access_token: String,
    refresh_token: Option<String>,
    expires_at_ms: Option<i64>,
    issuer: String,
    client_id: String,
    client_secret: Option<String>,
    auth_method: String,
    token_endpoint: String,
    resource: String,
}

fn token_record_to_json(record: &TokenRecord) -> String {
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

fn token_record_from_json(raw: &str) -> Result<TokenRecord, String> {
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

fn normalized_issuer(raw: &str) -> String {
    raw.trim_end_matches('/').to_owned()
}

fn begin_flow(
    data_dir: &Path,
    state: &DispatchState,
    payload: OAuthBeginPayload,
) -> Result<Value, String> {
    let account_id = resolve_account(data_dir, state, payload.account)?;
    let server_id = payload.server_id;
    let (server_url_text, settings) = http_oauth_definition(data_dir, &account_id, &server_id)?;
    let server_url = Url::parse(&server_url_text)
        .map_err(|_| format!("MCP server {server_id} carries an invalid URL."))?;
    let client = http_client()?;

    // Protected-resource metadata names the authorization server.
    let mut prm: Option<Value> = None;
    for candidate in well_known_candidates(&server_url, "oauth-protected-resource") {
        if let Ok(document) = fetch_json(&client, &candidate, &server_url) {
            prm = Some(document);
            break;
        }
    }
    let Some(prm) = prm else {
        return Err(format!(
            "MCP server {server_id} did not publish OAuth metadata at {}; protected-resource discovery failed.",
            server_url.origin().ascii_serialization()
        ));
    };
    let prm_scopes = string_array_field(&prm, "scopes_supported");
    let authorization_server = string_array_field(&prm, "authorization_servers")
        .into_iter()
        .next()
        .ok_or_else(|| {
            format!("MCP server {server_id} does not name an authorization server in its OAuth metadata.")
        })?;
    let as_url = Url::parse(&authorization_server)
        .map_err(|_| format!("MCP server {server_id} named an invalid authorization server."))?;

    // Authorization-server metadata (RFC 8414 first, OIDC discovery
    // as the fallback clients must also speak).
    let mut metadata: Option<Value> = None;
    for name in ["oauth-authorization-server", "openid-configuration"] {
        for candidate in well_known_candidates(&as_url, name) {
            if let Ok(document) = fetch_json(&client, &candidate, &server_url) {
                metadata = Some(document);
                break;
            }
        }
        if metadata.is_some() {
            break;
        }
    }
    let Some(metadata) = metadata else {
        return Err(format!(
            "the authorization server at {} did not publish OAuth metadata.",
            as_url.origin().ascii_serialization()
        ));
    };
    let issuer = string_field(&metadata, "issuer")
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| normalized_issuer(&authorization_server));
    if normalized_issuer(&issuer) != normalized_issuer(&authorization_server) {
        return Err(format!(
            "the authorization server metadata issuer ({issuer}) does not match the server ({authorization_server}); refusing to continue."
        ));
    }
    let authorization_endpoint = string_field(&metadata, "authorization_endpoint")
        .ok_or_else(|| {
            "the authorization server metadata names no authorization endpoint.".to_owned()
        })?
        .to_owned();
    let token_endpoint = string_field(&metadata, "token_endpoint")
        .ok_or_else(|| "the authorization server metadata names no token endpoint.".to_owned())?
        .to_owned();
    let supported_methods = string_array_field(&metadata, "token_endpoint_auth_methods_supported");
    let registration_endpoint =
        string_field(&metadata, "registration_endpoint").map(ToOwned::to_owned);

    // Client identity: the definition's pre-registered pair when it
    // names one, dynamic registration otherwise.
    let (client_id, client_secret, auth_method) = match &settings.client_id_env {
        Some(variable) => {
            let client_id = env_reference(variable)?;
            let client_secret = match &settings.client_secret_env {
                Some(secret_variable) => {
                    let resolved = env_reference(secret_variable)?;
                    choose_auth_method(&supported_methods, true)
                        .map_err(|reason| format!("MCP server {server_id}: {reason}"))?;
                    Some(resolved)
                }
                None => None,
            };
            let method = choose_auth_method(&supported_methods, client_secret.is_some())
                .map_err(|reason| format!("MCP server {server_id}: {reason}"))?;
            (client_id, client_secret, method)
        }
        None => {
            let Some(endpoint) = registration_endpoint else {
                return Err(format!(
                    "MCP server {server_id} does not offer client registration; configure clientIdEnv/clientSecretEnv in its oauth block."
                ));
            };
            let endpoint_url = validate_fetch_url(&endpoint, &server_url)?;
            // A registration request carries no credential yet; the
            // method choice is fixed after the answer, from whether
            // the server issued a secret.
            let chosen = choose_auth_method(&supported_methods, true)
                .unwrap_or_else(|_| "client_secret_basic".to_owned());
            let body = json!({
                "client_name": "OpenButler",
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "redirect_uris": [OAUTH_REDIRECT_URI],
                "token_endpoint_auth_method": chosen,
            });
            let response = client
                .post(endpoint_url.clone())
                .header(reqwest::header::ACCEPT, "application/json")
                .json(&body)
                .send()
                .map_err(|error| {
                    format!("client registration at {endpoint_url} failed: {error}")
                })?;
            let status = response.status();
            let document: Value = response.json().unwrap_or(Value::Null);
            if !status.is_success() {
                let detail = string_field(&document, "error_description")
                    .or_else(|| string_field(&document, "error"))
                    .map(|text| format!(": {text}"))
                    .unwrap_or_default();
                return Err(format!(
                    "client registration at {endpoint_url} answered HTTP {}{detail}",
                    status.as_u16()
                ));
            }
            let client_id = string_field(&document, "client_id")
                .ok_or_else(|| "client registration answered without a client_id.".to_owned())?
                .to_owned();
            let client_secret = string_field(&document, "client_secret").map(ToOwned::to_owned);
            let method = choose_auth_method(&supported_methods, client_secret.is_some())
                .unwrap_or_else(|_| "none".to_owned());
            (client_id, client_secret, method)
        }
    };

    let verifier = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    let state_value = uuid::Uuid::new_v4().simple().to_string();
    let resource = server_url_text.clone();
    let scopes = if settings.scopes.is_empty() {
        prm_scopes
    } else {
        settings.scopes.clone()
    };

    let mut authorize = Url::parse(&authorization_endpoint).map_err(|_| {
        "the authorization server metadata names an invalid authorization endpoint.".to_owned()
    })?;
    if !matches!(authorize.scheme(), "http" | "https") {
        return Err(
            "the authorization server metadata names an invalid authorization endpoint.".to_owned(),
        );
    }
    {
        let mut pairs = authorize.query_pairs_mut();
        pairs.clear();
        pairs.append_pair("response_type", "code");
        pairs.append_pair("client_id", &client_id);
        pairs.append_pair("redirect_uri", OAUTH_REDIRECT_URI);
        pairs.append_pair("code_challenge", &challenge);
        pairs.append_pair("code_challenge_method", "S256");
        pairs.append_pair("state", &state_value);
        pairs.append_pair("resource", &resource);
        if !scopes.is_empty() {
            pairs.append_pair("scope", &scopes.join(" "));
        }
    }

    let pending = PendingFlow {
        verifier,
        state: state_value,
        issuer: normalized_issuer(&issuer),
        client_id,
        client_secret,
        token_endpoint,
        auth_method,
        resource,
        scopes,
    };
    store_set(
        data_dir,
        &token_key(&account_id, &server_id, true),
        &pending_to_json(&pending),
    )?;
    Ok(json!({ "authorizationUrl": authorize.to_string() }))
}

fn complete_flow(
    data_dir: &Path,
    state: &DispatchState,
    payload: OAuthCompletePayload,
) -> Result<Value, String> {
    let account_id = resolve_account(data_dir, state, payload.account)?;
    let server_id = payload.server_id;
    let pending_key = token_key(&account_id, &server_id, true);
    let Some(raw) = store_get(data_dir, &pending_key)? else {
        return Err(format!(
            "No OAuth flow is pending for {server_id}. Start one with: openbutler mcp auth {server_id} --account <username>."
        ));
    };
    let pending = pending_from_json(&raw)?;
    let callback = Url::parse(&payload.callback_url).map_err(|_| {
        "The pasted callback is not a URL the browser was sent to; paste the full address from the browser bar.".to_owned()
    })?;
    let query: BTreeMap<String, String> = callback
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    if let Some(error) = query.get("error") {
        let detail = query
            .get("error_description")
            .map(|description| format!(": {description}"))
            .unwrap_or_default();
        return Err(format!(
            "the authorization server refused the request: {error}{detail}"
        ));
    }
    let Some(code) = query.get("code") else {
        return Err(
            "The pasted callback carries no authorization code; approve the request and paste the full callback address.".to_owned(),
        );
    };
    if query.get("state").map(String::as_str) != Some(pending.state.as_str()) {
        return Err(
            "The callback state does not match the pending OAuth flow; start the flow again with openbutler mcp auth."
                .to_owned(),
        );
    }
    if let Some(iss) = query.get("iss")
        && normalized_issuer(iss) != pending.issuer
    {
        return Err(
            "The callback issuer does not match the authorization server that started this flow; nothing was exchanged."
                .to_owned(),
        );
    }

    let server_url = Url::parse(&pending.resource)
        .map_err(|_| "the pending OAuth flow carries an invalid resource.".to_owned())?;
    let endpoint = validate_fetch_url(&pending.token_endpoint, &server_url)?;
    let client = http_client()?;
    let form = [
        ("grant_type", "authorization_code".to_owned()),
        ("code", code.clone()),
        ("redirect_uri", OAUTH_REDIRECT_URI.to_owned()),
        ("resource", pending.resource.clone()),
        ("code_verifier", pending.verifier.clone()),
    ];
    let granted = token_post(
        &client,
        &endpoint,
        &form,
        &pending.auth_method,
        &pending.client_id,
        pending.client_secret.as_deref(),
    )
    .map_err(|failure| failure.message)?;
    let access_token = string_field(&granted, "access_token")
        .ok_or_else(|| "the token response carries no access_token.".to_owned())?
        .to_owned();
    let record = TokenRecord {
        access_token,
        refresh_token: string_field(&granted, "refresh_token").map(ToOwned::to_owned),
        expires_at_ms: expires_at_ms_grant(&granted),
        issuer: pending.issuer.clone(),
        client_id: pending.client_id.clone(),
        client_secret: pending.client_secret.clone(),
        auth_method: pending.auth_method.clone(),
        token_endpoint: pending.token_endpoint.clone(),
        resource: pending.resource.clone(),
    };
    store_set(
        data_dir,
        &token_key(&account_id, &server_id, false),
        &token_record_to_json(&record),
    )?;
    store_delete(data_dir, &pending_key)?;
    let username = UserStore::new(data_dir)
        .username(&account_id)
        .unwrap_or_else(|_| account_id.clone());
    Ok(json!({ "sentence": format!("Connected {server_id} for {username}.") }))
}

/// A fresh access token for one turn, or `None` when the account has
/// never authorized the server (the server then answers 401 itself,
/// honestly). A record inside the refresh skew is refreshed once;
/// `invalid_grant` drops the stored record so the next turn starts
/// clean, and every other refresh failure is returned as an error
/// for the kernel to log — never a silent retry loop.
pub fn ensure_access_token(
    data_dir: &Path,
    account_id: &str,
    server_id: &str,
) -> Result<Option<String>, String> {
    let key = token_key(account_id, server_id, false);
    let Some(raw) = store_get(data_dir, &key)? else {
        return Ok(None);
    };
    let record = token_record_from_json(&raw)?;
    let fresh = match record.expires_at_ms {
        None => true,
        Some(expires_at) => expires_at - now_ms() > 60_000,
    };
    if fresh {
        return Ok(Some(record.access_token));
    }
    let Some(refresh_token) = record.refresh_token.clone() else {
        eprintln!(
            "openbutlerd: OAuth token for MCP server {server_id} is expired and carries no refresh token; sending it stale"
        );
        return Ok(Some(record.access_token));
    };
    let server_url = Url::parse(&record.resource)
        .map_err(|_| "the stored OAuth token carries an invalid resource.".to_owned())?;
    let endpoint = validate_fetch_url(&record.token_endpoint, &server_url)?;
    let client = http_client()?;
    let form = [
        ("grant_type", "refresh_token".to_owned()),
        ("refresh_token", refresh_token),
        ("resource", record.resource.clone()),
    ];
    let granted = match token_post(
        &client,
        &endpoint,
        &form,
        &record.auth_method,
        &record.client_id,
        record.client_secret.as_deref(),
    ) {
        Ok(granted) => granted,
        Err(failure) if failure.code.as_deref() == Some("invalid_grant") => {
            eprintln!(
                "openbutlerd: OAuth refresh token for MCP server {server_id} was rejected (invalid_grant); dropping the stored token"
            );
            store_delete(data_dir, &key)?;
            return Ok(None);
        }
        Err(failure) => return Err(failure.message),
    };
    let access_token = string_field(&granted, "access_token")
        .ok_or_else(|| "the refresh response carries no access_token.".to_owned())?
        .to_owned();
    let rotated = TokenRecord {
        access_token: access_token.clone(),
        refresh_token: string_field(&granted, "refresh_token")
            .map(ToOwned::to_owned)
            .or_else(|| record.refresh_token.clone()),
        expires_at_ms: expires_at_ms_grant(&granted).or(record.expires_at_ms),
        issuer: record.issuer.clone(),
        client_id: record.client_id.clone(),
        client_secret: record.client_secret.clone(),
        auth_method: record.auth_method.clone(),
        token_endpoint: record.token_endpoint.clone(),
        resource: record.resource.clone(),
    };
    store_set(data_dir, &key, &token_record_to_json(&rotated))?;
    Ok(Some(access_token))
}

pub(crate) fn begin(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> openbutler_protocol::DaemonResponse {
    let payload: OAuthBeginPayload = match request.parse() {
        Ok(payload) => payload,
        Err(error) => return failure(request, error.to_string()),
    };
    let server_id = payload.server_id.clone();
    let result = begin_flow(data_dir, state, payload);
    match &result {
        Ok(_) => audit_event(
            data_dir,
            state,
            "audit.oauth_flow",
            &server_id,
            "ok",
            "begin",
        ),
        Err(_) => audit_event(
            data_dir,
            state,
            "audit.oauth_flow",
            &server_id,
            "failed",
            "begin",
        ),
    }
    match result {
        Ok(payload) => success(request, payload),
        Err(error) => failure(request, error),
    }
}

pub(crate) fn complete(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> openbutler_protocol::DaemonResponse {
    let payload: OAuthCompletePayload = match request.parse() {
        Ok(payload) => payload,
        Err(error) => return failure(request, error.to_string()),
    };
    let server_id = payload.server_id.clone();
    let result = complete_flow(data_dir, state, payload);
    match &result {
        Ok(_) => audit_event(
            data_dir,
            state,
            "audit.oauth_flow",
            &server_id,
            "ok",
            "complete",
        ),
        Err(_) => audit_event(
            data_dir,
            state,
            "audit.oauth_flow",
            &server_id,
            "failed",
            "complete",
        ),
    }
    match result {
        Ok(payload) => success(request, payload),
        Err(error) => failure(request, error),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn server_url(raw: &str) -> Url {
        Url::parse(raw).unwrap()
    }

    #[test]
    fn fetch_urls_must_be_https_outside_loopback() {
        let remote = server_url("https://8.8.8.8/mcp");
        assert!(validate_fetch_url("https://8.8.8.8/token", &remote).is_ok());
        let plain = validate_fetch_url("http://8.8.8.8/token", &remote)
            .expect_err("plain http to a public host is refused");
        assert!(plain.contains("must use HTTPS"), "{plain}");
        let loopback_as = validate_fetch_url("http://127.0.0.1:9000/token", &remote)
            .expect_err("a loopback issuer cannot downgrade a remote server");
        assert!(loopback_as.contains("must use HTTPS"), "{loopback_as}");
    }

    #[test]
    fn loopback_servers_may_use_loopback_http() {
        let local = server_url("http://127.0.0.1:9000/mcp");
        assert!(validate_fetch_url("http://127.0.0.1:9001/token", &local).is_ok());
        assert!(validate_fetch_url("http://localhost:9001/token", &local).is_ok());
    }

    #[test]
    fn non_public_targets_are_refused() {
        let remote = server_url("https://8.8.8.8/mcp");
        for raw in [
            "https://192.168.1.10/token",
            "https://10.0.0.5/token",
            "https://169.254.169.254/latest/meta-data",
            "https://127.0.0.1/token",
            "https://[fd00::1]/token",
            "https://[fe80::1]/token",
        ] {
            let error = validate_fetch_url(raw, &remote)
                .err()
                .unwrap_or_else(|| panic!("{raw} must be refused"));
            assert!(error.contains("non-public"), "{raw}: {error}");
        }
    }

    #[test]
    fn auth_method_choice_follows_the_advertised_set() {
        let both = vec![
            "client_secret_basic".to_owned(),
            "client_secret_post".to_owned(),
            "none".to_owned(),
        ];
        assert_eq!(
            choose_auth_method(&both, true).unwrap(),
            "client_secret_basic"
        );
        assert_eq!(choose_auth_method(&both, false).unwrap(), "none");
        let post_only = vec!["client_secret_post".to_owned()];
        assert_eq!(
            choose_auth_method(&post_only, true).unwrap(),
            "client_secret_post"
        );
        assert!(choose_auth_method(&post_only, false).is_err());
        assert_eq!(
            choose_auth_method(&[], true).unwrap(),
            "client_secret_basic"
        );
        assert_eq!(choose_auth_method(&[], false).unwrap(), "none");
    }

    #[test]
    fn well_known_candidates_insert_before_the_path() {
        let base = server_url("https://example.com/tenant/mcp");
        assert_eq!(
            well_known_candidates(&base, "oauth-protected-resource"),
            [
                "https://example.com/.well-known/oauth-protected-resource/tenant/mcp",
                "https://example.com/.well-known/oauth-protected-resource",
            ]
        );
        let root = server_url("https://auth.example.com");
        assert_eq!(
            well_known_candidates(&root, "oauth-authorization-server"),
            ["https://auth.example.com/.well-known/oauth-authorization-server"]
        );
    }
}
