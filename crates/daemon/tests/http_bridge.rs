#![allow(clippy::unwrap_used, clippy::expect_used)]
//! The HTTP bridge: `POST /api/{action}` carries the same envelope the IPC door
//! carries, behind the cookie + origin gate, and dispatches into the same host.
//!
//! Fail-before: every sentence asserted here is the one the socket door answers
//! with, so a divergence between the two transports fails this suite.

use std::path::{Path, PathBuf};

use openbutler_daemon::dispatch::Host;
use openbutler_daemon::server::http::{AssetsSource, WebOptions, WebServer, start_web_server};

fn scratch(tag: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("ob-bridge-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    base
}

fn write_bundle(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("index.html"), "<!doctype html><title>x</title>\n").unwrap();
}

fn start(tag: &str) -> WebServer {
    let root = scratch(tag);
    let assets = root.join("client");
    write_bundle(&assets);
    start_web_server(WebOptions {
        bind: "127.0.0.1:0".to_owned(),
        data_dir: root.join("data"),
        assets: AssetsSource::Explicit(assets),
        host: std::sync::Arc::new(Host::new()),
    })
    .expect("server must start on loopback")
}

/// One keep-alive-free request. `body: None` sends no body at all.
async fn request(
    addr: std::net::SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> (u16, Vec<(String, String)>, String) {
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("loopback connect");
    let mut head =
        format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        head.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    head.push_str("\r\n");
    head.push_str(body.unwrap_or(""));
    tokio::io::AsyncWriteExt::write_all(&mut stream, head.as_bytes())
        .await
        .expect("request write");
    let mut raw = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut raw)
        .await
        .expect("response read");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").expect("head and body");
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse::<u16>()
        .expect("numeric status");
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    (status, headers, body.to_owned())
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// The cookie the API gate accepts, taken from the one-shot pairing link.
async fn paired_cookie(server: &WebServer) -> String {
    let (status, headers, _) = request(
        server.addr(),
        "GET",
        &format!("/auth/pair?t={}", server.pair_token()),
        &[],
        None,
    )
    .await;
    assert_eq!(status, 302, "the link pairs a browser");
    header(&headers, "set-cookie")
        .expect("a session cookie is set")
        .strip_prefix("openbutler_web=")
        .expect("the session cookie name")
        .split(';')
        .next()
        .expect("the cookie value")
        .to_owned()
}

fn envelope(body: &str) -> serde_json::Value {
    serde_json::from_str(body).expect("the bridge answers an envelope")
}

#[tokio::test]
async fn a_paired_browser_reaches_an_action() {
    let server = start("status");
    let cookie = format!("openbutler_web={}", paired_cookie(&server).await);
    let (status, _, body) = request(
        server.addr(),
        "POST",
        "/api/status",
        &[("Cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, 200);
    let answer = envelope(&body);
    assert_eq!(answer["ok"], true, "status succeeds: {answer}");
    assert!(
        answer["result"]["pid"].as_u64().is_some(),
        "the answer is the host's own status: {answer}"
    );
    server.close().await;
}

#[tokio::test]
async fn a_local_action_is_refused_with_the_socket_sentence() {
    let server = start("local");
    let cookie = format!("openbutler_web={}", paired_cookie(&server).await);
    let (status, _, body) = request(
        server.addr(),
        "POST",
        "/api/admin.create",
        &[("Cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(
        status, 200,
        "an action refusal is an envelope, not a transport error"
    );
    let answer = envelope(&body);
    assert_eq!(answer["ok"], false);
    assert_eq!(
        answer["error"], "The admin account is created on the host machine only.",
        "the bridge applies the same exposure gate as the TCP door"
    );
    server.close().await;
}

#[tokio::test]
async fn a_name_outside_the_catalog_is_refused_over_http_too() {
    let server = start("unknown");
    let cookie = format!("openbutler_web={}", paired_cookie(&server).await);
    let (_, _, body) = request(
        server.addr(),
        "POST",
        "/api/team.manage",
        &[("Cookie", &cookie)],
        None,
    )
    .await;
    let answer = envelope(&body);
    assert_eq!(answer["error"], "Unknown IPC action: team.manage");
    server.close().await;
}

#[tokio::test]
async fn the_envelope_may_carry_the_payload() {
    let server = start("envelope");
    let cookie = format!("openbutler_web={}", paired_cookie(&server).await);
    let body = r#"{"version":2,"id":"t-1","action":"session.search","payload":{"query":"docker"}}"#;
    let (status, _, answer) = request(
        server.addr(),
        "POST",
        "/api/session.search",
        &[("Cookie", &cookie)],
        Some(body),
    )
    .await;
    assert_eq!(status, 200);
    let answer = envelope(&answer);
    assert_eq!(answer["id"], "t-1", "the host echoes the caller's id");
    assert_ne!(
        answer["error"], "Unknown IPC action: session.search",
        "the action reached its handler"
    );
    server.close().await;
}

#[tokio::test]
async fn a_body_for_another_action_is_rejected_before_dispatch() {
    let server = start("mismatch");
    let cookie = format!("openbutler_web={}", paired_cookie(&server).await);
    let body = r#"{"version":2,"id":"t-2","action":"status","payload":{}}"#;
    let (status, _, answer) = request(
        server.addr(),
        "POST",
        "/api/config.report",
        &[("Cookie", &cookie)],
        Some(body),
    )
    .await;
    assert_eq!(status, 400);
    assert!(
        answer.contains("The path names config.report but the envelope carries status."),
        "the refusal names both: {answer}"
    );
    server.close().await;
}

#[tokio::test]
async fn a_live_session_is_refused_with_its_reason() {
    let server = start("attach");
    let cookie = format!("openbutler_web={}", paired_cookie(&server).await);
    let (status, _, body) = request(
        server.addr(),
        "POST",
        "/api/attach",
        &[("Cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, 200);
    let answer = envelope(&body);
    assert_eq!(answer["ok"], false);
    assert_eq!(
        answer["error"],
        "Live sessions stream over the IPC connection; the browser bridge answers one request at a time."
    );
    server.close().await;
}

#[tokio::test]
async fn an_unpaired_browser_never_reaches_the_bridge() {
    let server = start("unpaired");
    let (status, _, _) = request(server.addr(), "POST", "/api/status", &[], None).await;
    assert_eq!(status, 401, "the cookie gate answers first");
    server.close().await;
}
