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

mod discovery;
mod flow;
mod store;
mod token;

#[cfg(test)]
mod tests;

pub use token::ensure_access_token;

use flow::{begin_flow, complete_flow};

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
