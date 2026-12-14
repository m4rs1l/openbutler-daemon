#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::discovery::{validate_fetch_url, well_known_candidates};
use super::token::choose_auth_method;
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
