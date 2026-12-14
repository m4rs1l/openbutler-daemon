use super::discovery::{
    fetch_json, http_client, string_array_field, string_field, validate_fetch_url,
    well_known_candidates,
};
use super::store::{
    PendingFlow, TokenRecord, env_reference, http_oauth_definition, normalized_issuer,
    pending_from_json, pending_to_json, resolve_account, store_delete, store_get, store_set,
    token_key, token_record_to_json,
};
use super::token::{choose_auth_method, expires_at_ms_grant, token_post};
use super::*;

pub(super) fn begin_flow(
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

pub(super) fn complete_flow(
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
