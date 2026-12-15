//! `oauth.begin` / `oauth.complete` pins plus the per-turn token
//! resolution: discovery, dynamic client registration, PKCE, the
//! code exchange, refresh rotation, and every refusal that must
//! happen before anything is stored or sent.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use openbutler_daemon::auth::UserStore;
use openbutler_daemon::dispatch::oauth::ensure_access_token;
use openbutler_daemon::dispatch::{self, Host};
use openbutler_daemon::keys::account::provider_key;
use openbutler_daemon::settings::mcp::{load_account_mcp, resolved_definitions, save_account_mcp};
use openbutler_daemon::settings::schema::{McpOAuthSettings, McpServerState};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

mod common;

use common::temp_data_dir;

#[derive(Clone, Default)]
struct Fixture {
    base: Arc<Mutex<String>>,
    registrations: Arc<Mutex<Vec<Value>>>,
    token_forms: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
    token_auth: Arc<Mutex<Vec<Option<String>>>>,
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("0");
                out.push(u8::from_str_radix(hex, 16).unwrap_or(0));
                index += 3;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_form(body: &str) -> BTreeMap<String, String> {
    body.split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (percent_decode(key), percent_decode(value)))
        .collect()
}

async fn start_fixture() -> Fixture {
    let fixture = Fixture::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    *fixture.base.lock().unwrap() = base;
    let app = Router::new()
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get({
                let fixture = fixture.clone();
                move || {
                    let fixture = fixture.clone();
                    async move {
                        Json(json!({
                            "authorization_servers": [*fixture.base.lock().unwrap()],
                            "scopes_supported": ["read"],
                        }))
                    }
                }
            }),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get({
                let fixture = fixture.clone();
                move || {
                    let fixture = fixture.clone();
                    async move {
                        let base = fixture.base.lock().unwrap().clone();
                        Json(json!({
                            "issuer": base,
                            "authorization_endpoint": format!("{base}/authorize"),
                            "token_endpoint": format!("{base}/token"),
                            "registration_endpoint": format!("{base}/register"),
                            "token_endpoint_auth_methods_supported": ["client_secret_basic", "none"],
                        }))
                    }
                }
            }),
        )
        .route(
            "/register",
            post({
                let fixture = fixture.clone();
                move |Json(body): Json<Value>| {
                    let fixture = fixture.clone();
                    async move {
                        fixture.registrations.lock().unwrap().push(body);
                        Json(json!({
                            "client_id": "test-client",
                            "client_secret": "test-secret",
                        }))
                    }
                }
            }),
        )
        .route(
            "/token",
            post({
                let fixture = fixture.clone();
                move |headers: HeaderMap, body: String| {
                    let fixture = fixture.clone();
                    async move {
                        let form = parse_form(&body);
                        let authorization = headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            .map(ToOwned::to_owned);
                        let grant = form.get("grant_type").cloned().unwrap_or_default();
                        fixture.token_auth.lock().unwrap().push(authorization);
                        fixture.token_forms.lock().unwrap().push(form);
                        if grant == "refresh_token" {
                            Json(json!({
                                "access_token": "access-2",
                                "refresh_token": "refresh-2",
                                "expires_in": 3600,
                                "token_type": "Bearer",
                            }))
                        } else {
                            Json(json!({
                                "access_token": "access-1",
                                "refresh_token": "refresh-1",
                                "expires_in": 3600,
                                "token_type": "Bearer",
                            }))
                        }
                    }
                }
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    fixture
}

fn seed_account(dir: &Path, servers: BTreeMap<String, McpServerState>) -> String {
    let alice = UserStore::new(dir)
        .create("alice", "correct horse battery")
        .expect("seed admin")
        .id;
    save_account_mcp(dir, &alice, &servers).expect("save mcp definitions");
    alice
}

fn http_server(url: &str, oauth: Option<McpOAuthSettings>) -> McpServerState {
    McpServerState::Http {
        transport: "http",
        url: url.to_owned(),
        headers: BTreeMap::new(),
        oauth,
    }
}

fn call(dir: &Path, id: &str, action: &str, payload: Value) -> DaemonResponse {
    let host = Host::new();
    let mut state = dispatch::DispatchState::new();
    state.trust_machine_identity();
    let mut request = DaemonRequest::new(id, action);
    if let Value::Object(fields) = payload {
        for (key, value) in fields {
            request.payload.insert(key, value);
        }
    }
    dispatch::handle(&host, dir, &mut state, &request)
}

/// The async twin of `call`: production dispatch runs on blocking
/// threads, and the blocking OAuth client must be created and
/// dropped there too.
async fn call_blocking(dir: &Path, id: &str, action: &str, payload: Value) -> DaemonResponse {
    let dir = dir.to_path_buf();
    let id = id.to_owned();
    let action = action.to_owned();
    tokio::task::spawn_blocking(move || call(&dir, &id, &action, payload))
        .await
        .expect("dispatch join")
}

async fn ok_blocking(dir: &Path, id: &str, action: &str, payload: Value) -> Value {
    match call_blocking(dir, id, action, payload).await {
        DaemonResponse::Success { result, .. } => result,
        DaemonResponse::Failure { error, .. } => panic!("expected success, got {error}"),
    }
}

async fn refusal_blocking(dir: &Path, id: &str, action: &str, payload: Value) -> String {
    match call_blocking(dir, id, action, payload).await {
        DaemonResponse::Failure { error, .. } => error,
        DaemonResponse::Success { result, .. } => panic!("expected a refusal, got {result}"),
    }
}

fn refusal(dir: &Path, id: &str, action: &str, payload: Value) -> String {
    match call(dir, id, action, payload) {
        DaemonResponse::Failure { error, .. } => error,
        DaemonResponse::Success { result, .. } => panic!("expected a refusal, got {result}"),
    }
}

fn query_of(url_text: &str) -> BTreeMap<String, String> {
    url::Url::parse(url_text)
        .unwrap()
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect()
}

fn backend_get(dir: &Path, account: &str) -> Option<String> {
    openbutler_daemon::keys::backend(dir)
        .get(account)
        .expect("store read")
}

fn backend_set(dir: &Path, account: &str, value: &str) {
    openbutler_daemon::keys::backend(dir)
        .set(account, value)
        .expect("store write");
}

#[tokio::test]
async fn begin_discovers_registers_and_completes_then_refresh_rotates() {
    let dir = temp_data_dir("oauth-flow");
    let fixture = start_fixture().await;
    let base = fixture.base.lock().unwrap().clone();
    let server_url = format!("{base}/mcp");
    let alice = seed_account(
        &dir,
        BTreeMap::from([(
            "github".to_owned(),
            http_server(
                &server_url,
                Some(McpOAuthSettings {
                    client_id_env: None,
                    client_secret_env: None,
                    scopes: Vec::new(),
                }),
            ),
        )]),
    );

    let begun = ok_blocking(
        &dir,
        "o1",
        "oauth.begin",
        json!({ "serverId": "github", "account": "alice" }),
    )
    .await;
    let authorization_url = begun["authorizationUrl"]
        .as_str()
        .expect("authorizationUrl");
    let params = query_of(authorization_url);
    assert_eq!(params["response_type"], "code");
    assert_eq!(params["client_id"], "test-client");
    assert_eq!(
        params["redirect_uri"],
        "http://127.0.0.1:8319/oauth/callback"
    );
    assert_eq!(params["code_challenge_method"], "S256");
    assert_eq!(params["resource"], server_url);
    assert_eq!(params["scope"], "read");
    let state_value = params["state"].clone();
    assert!(!state_value.is_empty());

    {
        let registrations = fixture.registrations.lock().unwrap();
        assert_eq!(registrations.len(), 1);
        assert_eq!(registrations[0]["client_name"], "OpenButler");
        assert_eq!(
            registrations[0]["redirect_uris"][0],
            "http://127.0.0.1:8319/oauth/callback"
        );
    }

    let pending_key = provider_key(&format!("oauth-pending-{alice}-github"), 0);
    let pending_raw = backend_get(&dir, &pending_key).expect("pending flow stored");
    let pending: Value = serde_json::from_str(&pending_raw).unwrap();
    assert_eq!(pending["state"], state_value);
    assert_eq!(pending["client_id"], "test-client");
    assert_eq!(pending["client_secret"], "test-secret");
    assert_eq!(pending["auth_method"], "client_secret_basic");
    assert_eq!(pending["token_endpoint"], format!("{base}/token"));
    assert_eq!(pending["issuer"], base);
    let verifier = pending["verifier"].as_str().unwrap();
    assert_eq!(verifier.len(), 64);
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    assert_eq!(params["code_challenge"], challenge);

    let callback = format!(
        "http://127.0.0.1:8319/oauth/callback?code=authcode123&state={state_value}&iss={base}"
    );
    let completed = ok_blocking(
        &dir,
        "o2",
        "oauth.complete",
        json!({ "serverId": "github", "account": "alice", "callbackUrl": callback }),
    )
    .await;
    assert_eq!(completed["sentence"], "Connected github for alice.");

    {
        let forms = fixture.token_forms.lock().unwrap();
        assert_eq!(forms.len(), 1);
        assert_eq!(forms[0]["grant_type"], "authorization_code");
        assert_eq!(forms[0]["code"], "authcode123");
        assert_eq!(
            forms[0]["redirect_uri"],
            "http://127.0.0.1:8319/oauth/callback"
        );
        assert_eq!(forms[0]["resource"], server_url);
        assert_eq!(forms[0]["code_verifier"], verifier);
    }
    {
        let auth_headers = fixture.token_auth.lock().unwrap();
        let expected_basic = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("test-client:test-secret")
        );
        assert_eq!(auth_headers[0].as_deref(), Some(expected_basic.as_str()));
    }

    assert!(
        backend_get(&dir, &pending_key).is_none(),
        "the pending flow is consumed"
    );
    let token_key_name = provider_key(&format!("oauth-{alice}-github"), 0);
    let stored: Value =
        serde_json::from_str(&backend_get(&dir, &token_key_name).expect("token stored")).unwrap();
    assert_eq!(stored["access_token"], "access-1");
    assert_eq!(stored["refresh_token"], "refresh-1");
    assert!(stored["expires_at_ms"].as_i64().unwrap() > 0);

    // Backdate the record: the next resolution must refresh once and
    // store the rotated pair.
    let mut backdated = stored.clone();
    backdated["expires_at_ms"] = json!(0);
    backend_set(&dir, &token_key_name, &backdated.to_string());
    let refreshed = tokio::task::spawn_blocking({
        let dir = dir.clone();
        let alice = alice.clone();
        move || {
            ensure_access_token(
                &dir,
                &alice,
                "github",
                &openbutler_daemon::logging::Logger::discarded(),
            )
        }
    })
    .await
    .expect("ensure join")
    .expect("refresh resolves");
    assert_eq!(refreshed.as_deref(), Some("access-2"));
    let forms = fixture.token_forms.lock().unwrap();
    assert_eq!(forms.len(), 2);
    assert_eq!(forms[1]["grant_type"], "refresh_token");
    assert_eq!(forms[1]["refresh_token"], "refresh-1");
    drop(forms);
    let rotated: Value =
        serde_json::from_str(&backend_get(&dir, &token_key_name).expect("rotated token")).unwrap();
    assert_eq!(rotated["access_token"], "access-2");
    assert_eq!(rotated["refresh_token"], "refresh-2");
}

#[tokio::test]
async fn state_and_issuer_mismatches_exchange_nothing() {
    let dir = temp_data_dir("oauth-mismatch");
    let fixture = start_fixture().await;
    let base = fixture.base.lock().unwrap().clone();
    let server_url = format!("{base}/mcp");
    let alice = seed_account(
        &dir,
        BTreeMap::from([(
            "github".to_owned(),
            http_server(
                &server_url,
                Some(McpOAuthSettings {
                    client_id_env: None,
                    client_secret_env: None,
                    scopes: Vec::new(),
                }),
            ),
        )]),
    );
    let begun = ok_blocking(
        &dir,
        "o1",
        "oauth.begin",
        json!({ "serverId": "github", "account": "alice" }),
    )
    .await;
    let params = query_of(begun["authorizationUrl"].as_str().unwrap());

    let wrong_state = refusal_blocking(
        &dir,
        "o2",
        "oauth.complete",
        json!({
            "serverId": "github",
            "account": "alice",
            "callbackUrl": "http://127.0.0.1:8319/oauth/callback?code=x&state=wrong",
        }),
    )
    .await;
    assert!(
        wrong_state.contains("state does not match"),
        "{wrong_state}"
    );

    let wrong_iss = refusal_blocking(
        &dir,
        "o3",
        "oauth.complete",
        json!({
            "serverId": "github",
            "account": "alice",
            "callbackUrl": format!(
                "http://127.0.0.1:8319/oauth/callback?code=x&state={}&iss=https://evil.example",
                params["state"]
            ),
        }),
    )
    .await;
    assert!(wrong_iss.contains("issuer does not match"), "{wrong_iss}");

    assert!(
        fixture.token_forms.lock().unwrap().is_empty(),
        "no exchange happened"
    );
    let pending_key = provider_key(&format!("oauth-pending-{alice}-github"), 0);
    assert!(
        backend_get(&dir, &pending_key).is_some(),
        "the pending flow survives a refused callback"
    );
}

#[test]
fn unknown_stdio_and_oauthless_servers_refuse_begin() {
    let dir = temp_data_dir("oauth-refusals");
    let _alice = seed_account(
        &dir,
        BTreeMap::from([
            (
                "plain".to_owned(),
                http_server("https://example.com/mcp", None),
            ),
            (
                "local".to_owned(),
                McpServerState::Stdio {
                    command: "npx".to_owned(),
                    args: vec!["-y".to_owned(), "server".to_owned()],
                    env: BTreeMap::new(),
                    cwd: None,
                },
            ),
        ]),
    );

    let unknown = refusal(
        &dir,
        "o1",
        "oauth.begin",
        json!({ "serverId": "nope", "account": "alice" }),
    );
    assert_eq!(unknown, "Unknown MCP server \"nope\".");

    let oauthless = refusal(
        &dir,
        "o2",
        "oauth.begin",
        json!({ "serverId": "plain", "account": "alice" }),
    );
    assert!(oauthless.contains("no oauth block"), "{oauthless}");

    let stdio = refusal(
        &dir,
        "o3",
        "oauth.begin",
        json!({ "serverId": "local", "account": "alice" }),
    );
    assert!(stdio.contains("not an HTTP server"), "{stdio}");

    let no_pending = refusal(
        &dir,
        "o4",
        "oauth.complete",
        json!({
            "serverId": "plain",
            "account": "alice",
            "callbackUrl": "http://127.0.0.1:8319/oauth/callback?code=x&state=y",
        }),
    );
    assert_eq!(
        no_pending,
        "No OAuth flow is pending for plain. Start one with: openbutler mcp auth plain --account <username>."
    );
}

#[test]
fn definitions_round_trip_the_oauth_block_and_stdio_refuses_it() {
    let dir = temp_data_dir("oauth-schema");
    let oauth = McpOAuthSettings {
        client_id_env: Some("GH_CLIENT_ID".to_owned()),
        client_secret_env: Some("GH_CLIENT_SECRET".to_owned()),
        scopes: vec!["read".to_owned(), "user".to_owned()],
    };
    let alice = seed_account(
        &dir,
        BTreeMap::from([(
            "github".to_owned(),
            http_server("https://example.com/mcp", Some(oauth.clone())),
        )]),
    );
    let loaded = load_account_mcp(&dir, &alice).expect("definitions load");
    match &loaded["github"] {
        McpServerState::Http { oauth: loaded, .. } => {
            assert_eq!(loaded.as_ref(), Some(&oauth));
        }
        other => panic!("expected the HTTP definition, got {other:?}"),
    }
    let definitions = resolved_definitions(
        &dir,
        &alice,
        &openbutler_daemon::logging::Logger::discarded(),
    )
    .expect("definitions resolve");
    assert_eq!(definitions.len(), 1);
    assert!(definitions[0].oauth, "the def marker rides to the sidecar");

    // A stdio server carrying an oauth block is a closed-schema refusal.
    let file = dir.join("accounts").join(&alice).join("mcp.yaml");
    std::fs::write(
        &file,
        "bad:\n  transport: stdio\n  command: npx\n  args:\n    - \"-y\"\n    - server\n  env: {}\n  oauth:\n    scopes:\n      - read\n",
    )
    .unwrap();
    let error = load_account_mcp(&dir, &alice).expect_err("stdio oauth must refuse");
    assert!(error.contains("is not a stdio setting"), "{error}");
}
