#![allow(clippy::unwrap_used, clippy::expect_used)]
//! The HTTP surface: login, the bearer gate, the catalog and the action call.
//!
//! Every test runs a real listener on loopback with a scratch data directory,
//! so the sentences asserted here are the ones a third-party client will see.

use std::path::{Path, PathBuf};
use std::time::Duration;

use openbutler_daemon::auth::UserStore;
use openbutler_daemon::dispatch::Host;
use openbutler_daemon::server;
use openbutler_protocol::auth::{LOGIN_FAILED, SESSION_REFUSED};
use serde_json::Value;

fn scratch(tag: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("ob-http-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    base
}

async fn serve(dir: &Path) -> std::net::SocketAddr {
    serve_host(dir, false).await
}

/// The listener over a host the test can shape: readiness flips the
/// `/metrics` gauge the same way the boot sequence flips it.
async fn serve_host(dir: &Path, ready: bool) -> std::net::SocketAddr {
    let host = std::sync::Arc::new(Host::new());
    if ready {
        host.mark_ready();
    }
    server::http::serve_ws(
        "127.0.0.1:0",
        host,
        dir.to_path_buf(),
        Duration::from_millis(200),
    )
    .await
    .expect("the listener must open with an account")
}

/// One request, `Connection: close`, so reading to EOF is the whole answer.
async fn call(
    addr: std::net::SocketAddr,
    method: &str,
    target: &str,
    bearer: Option<&str>,
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let mut head =
        format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    if let Some(token) = bearer {
        head.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if let Some(body) = body {
        head.push_str("Content-Type: application/json\r\n");
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    head.push_str(body.unwrap_or(""));
    tokio::io::AsyncWriteExt::write_all(&mut stream, head.as_bytes())
        .await
        .expect("write");
    let mut raw = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut raw)
        .await
        .expect("read");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").expect("head and body");
    let status = head
        .split_whitespace()
        .nth(1)
        .expect("status")
        .parse::<u16>()
        .expect("numeric status");
    (status, body.to_owned())
}

fn json(body: &str) -> Value {
    serde_json::from_str(body).expect("a JSON body")
}

async fn login(addr: std::net::SocketAddr, password: &str) -> (u16, String) {
    call(
        addr,
        "POST",
        "/api/login",
        None,
        Some(&format!(
            r#"{{"username":"owner","password":"{password}","device":"test"}}"#
        )),
    )
    .await
}

#[tokio::test]
async fn a_login_token_reaches_an_action() {
    let dir = scratch("login");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let addr = serve(&dir).await;

    let (status, body) = login(addr, "correct horse battery").await;
    assert_eq!(status, 200);
    let answer = json(&body);
    let token = answer["token"].as_str().expect("a session token");
    assert!(answer["deviceId"].as_str().is_some());

    let (status, body) = call(addr, "POST", "/api/status", Some(token), None).await;
    assert_eq!(status, 200, "a bearer token reaches the dispatcher: {body}");
    let answer = json(&body);
    assert_eq!(answer["ok"], true);
    assert!(answer["result"]["pid"].as_u64().is_some());
}

#[tokio::test]
async fn a_wrong_password_answers_the_fixed_sentence() {
    let dir = scratch("wrong");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let addr = serve(&dir).await;
    let (status, body) = login(addr, "wrong password").await;
    assert_eq!(status, 401);
    assert_eq!(json(&body)["error"], LOGIN_FAILED);
}

#[tokio::test]
async fn a_login_body_past_the_login_limit_is_refused_on_length() {
    let dir = scratch("login-limit");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let addr = serve(&dir).await;

    // Far past any credential shape, well inside the frame cap the
    // router carries: the unauthenticated door must refuse on length
    // before any JSON tree is built for it.
    let filler = "x".repeat(20 * 1024);
    let (status, body) = call(
        addr,
        "POST",
        "/api/login",
        None,
        Some(&format!(r#"{{"username":"owner","password":"{filler}"}}"#)),
    )
    .await;
    assert_eq!(
        status, 413,
        "the login door caps its own body: {status} {body}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_action_without_a_token_is_refused() {
    let dir = scratch("no-token");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let addr = serve(&dir).await;
    let (status, body) = call(addr, "POST", "/api/status", None, None).await;
    assert_eq!(status, 401);
    assert_eq!(json(&body)["error"], SESSION_REFUSED);
}

#[tokio::test]
async fn an_unknown_action_is_not_found_with_the_catalog_sentence() {
    let dir = scratch("unknown");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let addr = serve(&dir).await;
    let (_, body) = login(addr, "correct horse battery").await;
    let token = json(&body)["token"].as_str().unwrap().to_owned();
    let (status, body) = call(addr, "POST", "/api/team.manage", Some(&token), None).await;
    assert_eq!(status, 404);
    let answer = json(&body);
    assert_eq!(answer["error"], "Unknown IPC action: team.manage");
    assert!(
        answer["id"].as_str().unwrap().starts_with("http-"),
        "a refusal carries a distinct id, not the door's name"
    );
}

#[tokio::test]
async fn a_streaming_action_points_at_the_websocket() {
    let dir = scratch("stream");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let addr = serve(&dir).await;
    let (_, body) = login(addr, "correct horse battery").await;
    let token = json(&body)["token"].as_str().unwrap().to_owned();
    let (status, body) = call(addr, "POST", "/api/attach", Some(&token), None).await;
    assert_eq!(status, 409);
    let answer = json(&body);
    assert!(answer["error"].as_str().unwrap().contains("/ws"));
    assert!(
        answer["id"].as_str().unwrap().starts_with("http-"),
        "a refusal carries a distinct id, not the door's name"
    );
}

#[tokio::test]
async fn a_local_action_is_refused_with_the_socket_sentence() {
    let dir = scratch("local");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let addr = serve(&dir).await;
    let (_, body) = login(addr, "correct horse battery").await;
    let token = json(&body)["token"].as_str().unwrap().to_owned();
    let (status, body) = call(addr, "POST", "/api/logs.tail", Some(&token), None).await;
    assert_eq!(status, 403, "a host-only refusal is a forbidden status");
    let answer = json(&body);
    assert_eq!(answer["ok"], false);
    assert_eq!(
        answer["error"],
        "Log files are read on the host machine only."
    );
}

#[tokio::test]
async fn a_member_action_without_the_capability_is_forbidden() {
    let dir = scratch("member-forbidden");
    let users = UserStore::new(&dir);
    users
        .create("owner", "correct horse battery")
        .expect("account");
    users
        .add("guest", "another adequately long password", "member")
        .expect("member");
    let addr = serve(&dir).await;
    let (status, body) = call(
        addr,
        "POST",
        "/api/login",
        None,
        Some(
            r#"{"username":"guest","password":"another adequately long password","device":"test"}"#,
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let token = json(&body)["token"].as_str().unwrap().to_owned();

    // `user.list` needs `users.manage`, which the member bundle lacks.
    let (status, body) = call(addr, "POST", "/api/user.list", Some(&token), None).await;
    assert_eq!(status, 403, "{body}");
    let answer = json(&body);
    assert_eq!(answer["ok"], false);
    assert_eq!(answer["error"], "Permission denied.");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_refused_payload_answers_bad_request() {
    let dir = scratch("bad-request");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let addr = serve(&dir).await;
    let (_, body) = login(addr, "correct horse battery").await;
    let token = json(&body)["token"].as_str().unwrap().to_owned();

    // `user.add` without a username: the dispatch refuses the payload.
    let (status, body) = call(
        addr,
        "POST",
        "/api/user.add",
        Some(&token),
        Some(
            r#"{"version":2,"id":"r1","action":"user.add","payload":{"password":"long enough password","role":"member"}}"#,
        ),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(json(&body)["ok"], false);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_body_for_another_action_is_rejected() {
    let dir = scratch("mismatch");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let addr = serve(&dir).await;
    let (_, body) = login(addr, "correct horse battery").await;
    let token = json(&body)["token"].as_str().unwrap().to_owned();
    let (status, body) = call(
        addr,
        "POST",
        "/api/config.report",
        Some(&token),
        Some(r#"{"version":2,"id":"t","action":"status","payload":{}}"#),
    )
    .await;
    assert_eq!(status, 400);
    assert!(json(&body)["error"].as_str().unwrap().contains("status"));
}

#[tokio::test]
async fn the_catalog_is_public_and_complete() {
    let dir = scratch("catalog");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let addr = serve(&dir).await;
    let (status, body) = call(addr, "GET", "/api/actions", None, None).await;
    assert_eq!(status, 200, "the surface is not a secret");
    let listed = json(&body);
    let entries = listed.as_array().expect("an array");
    assert_eq!(entries.len(), openbutler_protocol::ACTIONS.len());
    let search = entries
        .iter()
        .find(|entry| entry["name"] == "session.search")
        .expect("session.search is listed");
    assert_eq!(search["exposure"], "remote");
}

#[tokio::test]
async fn metrics_serves_the_host_numbers_behind_a_bearer() {
    let dir = scratch("metrics");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let addr = serve_host(&dir, true).await;

    // A scrape is a remote read like any other: no session, no numbers.
    let (status, body) = call(addr, "GET", "/metrics", None, None).await;
    assert_eq!(status, 401, "{body}");

    let (status, body) = login(addr, "correct horse battery").await;
    assert_eq!(status, 200);
    let token = json(&body)["token"]
        .as_str()
        .expect("a session token")
        .to_owned();

    // One counted answer through the action door, then its line appears.
    let (status, body) = call(addr, "POST", "/api/status", Some(&token), None).await;
    assert_eq!(status, 200, "{body}");

    let (status, body) = call(addr, "GET", "/metrics", Some(&token), None).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("openbutler_up 1"), "{body}");
    assert!(
        body.contains("# TYPE openbutler_uptime_seconds gauge"),
        "{body}"
    );
    assert!(
        body.contains("# TYPE openbutler_process_resident_bytes gauge"),
        "{body}"
    );
    // The log writer's loss must be visible: a dropped record is a loss
    // the log itself cannot report.
    assert!(
        body.contains("# TYPE openbutler_log_dropped gauge"),
        "{body}"
    );
    assert!(
        body.contains("openbutler_requests_total{action=\"status\",outcome=\"success\"} 1"),
        "{body}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression (security hunt): the scrape carries host-wide action
/// counters, so a member token — which every equivalent dispatch
/// surface would deny — must not read it either. Only `host.manage`
/// holders scrape.
#[tokio::test]
async fn metrics_refuses_a_member_token() {
    let dir = scratch("metrics-member");
    let users = UserStore::new(&dir);
    users
        .create("owner", "correct horse battery")
        .expect("admin");
    users
        .add("guest", "correct horse battery", "member")
        .expect("member");
    let addr = serve_host(&dir, true).await;

    let (status, body) = call(
        addr,
        "POST",
        "/api/login",
        None,
        Some(r#"{"username":"guest","password":"correct horse battery","device":"test"}"#),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let token = json(&body)["token"]
        .as_str()
        .expect("a session token")
        .to_owned();

    let (status, body) = call(addr, "GET", "/metrics", Some(&token), None).await;
    assert_eq!(status, 403, "a member token must not scrape: {body}");
    assert!(!body.contains("openbutler_up"), "no gauges leak: {body}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression (security hunt): `stop` over the HTTP door used to
/// broadcast "host stopping" and mark the operator stop, then
/// silently drop the shutdown — nothing read
/// `shutdown_after_response` on the per-request door, so the
/// host kept running (and a restart spawned a replacement that
/// waited forever on the start lock).
#[tokio::test]
async fn stop_over_http_actually_shuts_the_host_down() {
    let dir = scratch("http-stop");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let host = std::sync::Arc::new(Host::new());
    let addr = server::http::serve_ws(
        "127.0.0.1:0",
        host.clone(),
        dir.clone(),
        Duration::from_millis(200),
    )
    .await
    .expect("the listener opens");

    let (status, body) = login(addr, "correct horse battery").await;
    assert_eq!(status, 200);
    let token = json(&body)["token"]
        .as_str()
        .expect("a session token")
        .to_owned();

    let (status, body) = call(addr, "POST", "/api/stop", Some(&token), None).await;
    assert_eq!(status, 200, "{body}");

    let mut shutdown = host.subscribe_shutdown();
    let stopped = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if *shutdown.borrow() {
                return;
            }
            shutdown.changed().await.expect("shutdown watch fires");
        }
    })
    .await;
    assert!(
        stopped.is_ok(),
        "the HTTP stop must reach the host's shutdown watch"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression (security hunt): the HTTP action door parsed the
/// request envelope without the JSON node/depth budget the framed
/// door enforces before parsing, so a valid token could force a
/// multi-megabyte document parse on every request. Over-budget
/// bodies now refuse before any parse, like the framed door.
#[tokio::test]
async fn an_over_budget_body_is_refused_before_parsing() {
    let dir = scratch("http-budget");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let addr = serve_host(&dir, true).await;
    let (status, body) = login(addr, "correct horse battery").await;
    assert_eq!(status, 200);
    let token = json(&body)["token"]
        .as_str()
        .expect("a session token")
        .to_owned();

    // 1_000_001 array elements: past the 1M-node budget, well
    // inside the 32 MiB body limit.
    let mut padded = String::from("{\"version\":2,\"id\":\"x\",\"action\":\"status\",\"pad\":[");
    for _ in 0..=1_000_000 {
        padded.push_str("0,");
    }
    padded.push_str("0]}");
    let (status, body) = call(addr, "POST", "/api/status", Some(&token), Some(&padded)).await;
    assert_eq!(
        status, 400,
        "over-budget bodies refuse before parsing: {body}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
