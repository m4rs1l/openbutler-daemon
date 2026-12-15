use super::discovery::{http_client, string_field, validate_fetch_url};
use super::store::{
    TokenRecord, store_delete, store_get, store_set, token_key, token_record_from_json,
    token_record_to_json,
};
use super::*;

/// `token_endpoint_auth_methods_supported` preference: a secret the
/// user configured is used with the strongest method the server
/// lists; without one only a public-client (`none`) flow proceeds.
pub(super) fn choose_auth_method(supported: &[String], has_secret: bool) -> Result<String, String> {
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

pub(super) fn token_post(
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

pub(super) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub(super) fn expires_at_ms_grant(body: &Value) -> Option<i64> {
    body.get("expires_in")
        .and_then(Value::as_i64)
        .map(|seconds| now_ms() + seconds.saturating_mul(1000))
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
    logger: &crate::logging::Logger,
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
        logger.warn(
            "oauth.token_unavailable",
            serde_json::json!({"server": server_id, "reason": "expired-no-refresh"})
                .as_object()
                .cloned()
                .unwrap_or_default(),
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
            logger.warn(
                "oauth.refresh_rejected",
                serde_json::json!({"server": server_id})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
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
