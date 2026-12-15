//! The product update pipeline against a loopback release server: a real
//! signed manifest, real digests, zero internet (the same rule the catalog
//! transport follows - a test that reaches the network fails on someone
//! else's box). Fixture manifests are literal JSON built in this file; the
//! expected asset names are spelled out here, never derived from the
//! production helpers under test.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;

use common::temp_data_dir;
use ed25519_dalek::{Signer, SigningKey};
use openbutler_daemon::update::{ManifestEndpoints, Outcome, ProductInstall, check_once_with_keys};
use openbutler_update::{Components, TrustedKey};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const KEY_ID: &str = "release-test";

fn test_key() -> (TrustedKey, SigningKey) {
    let signing = SigningKey::from_bytes(&[3u8; 32]);
    let key = TrustedKey {
        key_id: KEY_ID.to_owned(),
        public_key: signing.verifying_key().to_bytes(),
    };
    (key, signing)
}

fn entry_names() -> (&'static str, &'static str, &'static str) {
    #[cfg(windows)]
    {
        (
            "openbutlerd.exe",
            "openbutler.exe",
            "openbutler-executor.exe",
        )
    }
    #[cfg(not(windows))]
    {
        ("openbutlerd", "openbutler", "openbutler-executor")
    }
}

fn payload_tar(entry: &str, data: &[u8]) -> Vec<u8> {
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut builder = tar::Builder::new(encoder);
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();
    builder.append_data(&mut header, entry, data).unwrap();
    builder.finish().unwrap();
    builder.into_inner().unwrap().finish().unwrap()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Serves a signed manifest and its payloads over loopback HTTP. Returns
/// the endpoints, the trusted key, and a hit counter for payload fetches
/// (a reuse pass proves it did not re-download by letting the counter
/// stay put).
async fn serve_fixture(
    manifest_version: &str,
    signing: &SigningKey,
    tamper_payload: bool,
    payloads_served: usize,
) -> (
    ManifestEndpoints,
    TrustedKey,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://{address}");
    let target = openbutler_update::host_target();
    let (daemon_entry, cli_entry, executor_entry) = entry_names();
    let daemon_payload = payload_tar(daemon_entry, b"the new daemon bytes");
    let cli_payload = payload_tar(cli_entry, b"the new cli bytes");
    let executor_payload = payload_tar(executor_entry, b"the new executor bytes");
    let install_payload = payload_tar("bundle/placeholder", b"install");

    let asset = |name: &str, bytes: &[u8]| {
        serde_json::json!({
            "url": format!("{base}/{name}"),
            "sha256": sha256_hex(bytes),
            "size": bytes.len(),
            "format": "tar.gz",
            "entry": name_entry(name),
        })
    };
    fn name_entry(name: &str) -> &'static str {
        if name.starts_with("openbutlerd-") {
            #[cfg(windows)]
            {
                "openbutlerd.exe"
            }
            #[cfg(not(windows))]
            {
                "openbutlerd"
            }
        } else if name.starts_with("openbutler-executor-") {
            #[cfg(windows)]
            {
                "openbutler-executor.exe"
            }
            #[cfg(not(windows))]
            {
                "openbutler-executor"
            }
        } else if name.starts_with("openbutler-") && name.contains("-update.") {
            #[cfg(windows)]
            {
                "openbutler.exe"
            }
            #[cfg(not(windows))]
            {
                "openbutler"
            }
        } else {
            "bundle/"
        }
    }

    let daemon_name = format!("openbutlerd-0.2.6-{target}-update.tar.gz");
    let cli_name = format!("openbutler-0.0.28-{target}-update.tar.gz");
    let executor_name = format!("openbutler-executor-0.1.3-{target}-update.tar.gz");
    let install_name = format!("openbutler-{manifest_version}-{target}.tar.gz");

    let manifest = serde_json::json!({
        "schema": 1,
        "product": "openbutler",
        "version": manifest_version,
        "channel": "stable",
        "released_at": "2026-12-15T10:30:00Z",
        "key_id": KEY_ID,
        "min_updater": "0.1.0",
        "protocol": { "min": "0.2.0", "max": "0.2.0" },
        "components": { "daemon": "0.2.6", "cli": "0.0.28", "executor": "0.1.3" },
        "targets": {
            target: {
                "install": {
                    "url": format!("{base}/{install_name}"),
                    "sha256": sha256_hex(&install_payload),
                    "size": install_payload.len(),
                    "format": "tar.gz",
                    "entry": "bundle/",
                },
                "update": {
                    "daemon": asset(&daemon_name, &daemon_payload),
                    "cli": asset(&cli_name, &cli_payload),
                    "executor": asset(&executor_name, &executor_payload),
                }
            }
        }
    });
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    let signature: String = signing
        .sign(&manifest_bytes)
        .to_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();

    let served_daemon = if tamper_payload {
        payload_tar(daemon_entry, b"tampered bytes")
    } else {
        daemon_payload.clone()
    };
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    files.insert("/release-manifest.json".to_owned(), manifest_bytes);
    files.insert("/release-manifest.sig".to_owned(), signature.into_bytes());
    files.insert(format!("/{daemon_name}"), served_daemon);
    files.insert(format!("/{cli_name}"), cli_payload);
    files.insert(format!("/{executor_name}"), executor_payload);
    files.insert(format!("/{install_name}"), install_payload);

    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_by_server = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut head = Vec::new();
            let mut buffer = [0u8; 1024];
            loop {
                let read = stream.read(&mut buffer).await.unwrap();
                if read == 0 {
                    break;
                }
                head.extend_from_slice(&buffer[..read]);
                if head.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&head);
            // The real index enforces this: a request without a non-empty
            // User-Agent gets 403 (measured against GitHub, 2026-12-03).
            let has_user_agent = request.lines().any(|line| {
                line.to_ascii_lowercase()
                    .split_once(':')
                    .is_some_and(|(name, value)| {
                        name.trim() == "user-agent" && !value.trim().is_empty()
                    })
            });
            let path = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/")
                .to_owned();
            let is_payload = path.contains("-update.tar.gz");
            let (status, body) = if !has_user_agent {
                ("403 Forbidden", b"no user agent".to_vec())
            } else if is_payload {
                let hit = hits_by_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if hit >= payloads_served {
                    ("404 Not Found", b"payload gone".to_vec())
                } else {
                    match files.get(&path) {
                        Some(bytes) => ("200 OK", bytes.clone()),
                        None => ("404 Not Found", b"not found".to_vec()),
                    }
                }
            } else {
                match files.get(&path) {
                    Some(bytes) => ("200 OK", bytes.clone()),
                    None => ("404 Not Found", b"not found".to_vec()),
                }
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&body).await;
            let _ = stream.shutdown().await;
        }
    });

    let endpoints = ManifestEndpoints {
        manifest_url: format!("{base}/release-manifest.json"),
        signature_url: format!("{base}/release-manifest.sig"),
    };
    let (key, _) = test_key();
    (endpoints, key, hits)
}

fn installed() -> ProductInstall {
    ProductInstall {
        product_version: "2026.12.14".to_owned(),
        components: Components {
            daemon: "0.2.5".to_owned(),
            cli: "0.0.27".to_owned(),
            executor: "0.1.2".to_owned(),
        },
        target: openbutler_update::host_target(),
        prefix: PathBuf::from("/nonexistent-prefix"),
    }
}

#[tokio::test]
async fn a_newer_manifest_stages_the_whole_set() {
    let dir = temp_data_dir("update-stage");
    let (_, signing) = test_key();
    let (endpoints, key, _hits) = serve_fixture("2026.12.15", &signing, false, usize::MAX).await;

    let outcome =
        check_once_with_keys(&dir, &installed(), &endpoints, std::slice::from_ref(&key)).await;
    let Outcome::Staged { version, staged } = outcome else {
        panic!("expected a staged update, got {outcome:?}");
    };
    assert_eq!(version, "2026.12.15");
    assert!(
        staged.is_file(),
        "the stage marker exists: {}",
        staged.display()
    );
    let staged_root = dir.join("updates").join("2026.12.15").join("staged");
    let (daemon_entry, cli_entry, executor_entry) = entry_names();
    assert_eq!(
        std::fs::read(staged_root.join("daemon").join(daemon_entry)).unwrap(),
        b"the new daemon bytes"
    );
    assert_eq!(
        std::fs::read(staged_root.join("cli").join(cli_entry)).unwrap(),
        b"the new cli bytes"
    );
    assert_eq!(
        std::fs::read(staged_root.join("executor").join(executor_entry)).unwrap(),
        b"the new executor bytes"
    );
    assert_eq!(
        openbutler_daemon::notifications::unread_count(&dir, None),
        1,
        "one announcement"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_second_check_reuses_the_staging() {
    let dir = temp_data_dir("update-reuse");
    let (_, signing) = test_key();
    // Three payload fetches on the first pass; the server then refuses
    // payloads, so a second pass that re-downloaded would skip instead.
    let (endpoints, key, hits) = serve_fixture("2026.12.15", &signing, false, 3).await;

    let first =
        check_once_with_keys(&dir, &installed(), &endpoints, std::slice::from_ref(&key)).await;
    assert!(
        matches!(first, Outcome::Staged { .. }),
        "first pass stages: {first:?}"
    );
    let second =
        check_once_with_keys(&dir, &installed(), &endpoints, std::slice::from_ref(&key)).await;
    assert!(
        matches!(second, Outcome::Staged { .. }),
        "the second pass reuses the staging: {second:?}"
    );
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "payloads were fetched exactly once"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_same_release_is_up_to_date() {
    let dir = temp_data_dir("update-fresh");
    let (_, signing) = test_key();
    let (endpoints, key, _hits) = serve_fixture("2026.12.14", &signing, false, usize::MAX).await;
    let outcome =
        check_once_with_keys(&dir, &installed(), &endpoints, std::slice::from_ref(&key)).await;
    assert_eq!(outcome, Outcome::UpToDate);
    assert_eq!(
        openbutler_daemon::notifications::unread_count(&dir, None),
        0,
        "no news is no notification"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_downgrade_refuses() {
    let dir = temp_data_dir("update-downgrade");
    let (_, signing) = test_key();
    let (endpoints, key, _hits) = serve_fixture("2026.12.13", &signing, false, usize::MAX).await;
    let outcome =
        check_once_with_keys(&dir, &installed(), &endpoints, std::slice::from_ref(&key)).await;
    let Outcome::Skipped(reason) = outcome else {
        panic!("a downgrade must refuse cleanly, got {outcome:?}");
    };
    assert!(reason.contains("downgrade"), "{reason}");
    assert!(!dir.join("updates").join("2026.12.13").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_bad_signature_stages_nothing() {
    let dir = temp_data_dir("update-badsig");
    let (_, signing) = test_key();
    let (endpoints, _key, _hits) = serve_fixture("2026.12.15", &signing, false, usize::MAX).await;
    // Trust a different key than the one that signed: verification fails.
    let other = SigningKey::from_bytes(&[9u8; 32]);
    let wrong_key = TrustedKey {
        key_id: KEY_ID.to_owned(),
        public_key: other.verifying_key().to_bytes(),
    };
    let outcome = check_once_with_keys(
        &dir,
        &installed(),
        &endpoints,
        std::slice::from_ref(&wrong_key),
    )
    .await;
    let Outcome::Skipped(reason) = outcome else {
        panic!("a bad signature must skip, got {outcome:?}");
    };
    assert!(reason.contains("signature"), "{reason}");
    assert!(!dir.join("updates").exists(), "nothing staged");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_checksum_mismatch_stages_nothing() {
    let dir = temp_data_dir("update-baddigest");
    let (_, signing) = test_key();
    let (endpoints, key, _hits) = serve_fixture("2026.12.15", &signing, true, usize::MAX).await;
    let outcome =
        check_once_with_keys(&dir, &installed(), &endpoints, std::slice::from_ref(&key)).await;
    assert!(
        matches!(outcome, Outcome::Skipped(_)),
        "a failed verification is a quiet skip: {outcome:?}"
    );
    assert!(
        !dir.join("updates")
            .join("2026.12.15")
            .join("staged.json")
            .exists(),
        "nothing verified is ever marked staged"
    );
    assert_eq!(
        openbutler_daemon::notifications::unread_count(&dir, None),
        0,
        "a bad download is not news"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_switch_off_never_touches_the_network() {
    // `config update off` must short-circuit before any request: the
    // endpoints are unreachable on purpose, so `Disabled` proves no
    // connection was ever attempted (a request would surface as Skipped).
    let dir = temp_data_dir("update-disabled");
    std::fs::write(dir.join("settings.yaml"), "updateEnabled: false\n").unwrap();
    let endpoints = ManifestEndpoints {
        manifest_url: "http://127.0.0.1:9/release-manifest.json".to_owned(),
        signature_url: "http://127.0.0.1:9/release-manifest.sig".to_owned(),
    };
    let (_, signing) = test_key();
    let _ = signing;
    let outcome = check_once_with_keys(&dir, &installed(), &endpoints, &[]).await;
    assert_eq!(
        outcome,
        Outcome::Disabled,
        "the switch off answers without dialing"
    );
    assert_eq!(
        openbutler_daemon::notifications::unread_count(&dir, None),
        0,
        "a disabled retrieval is not news"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_update_switch_defaults_to_on() {
    let dir = temp_data_dir("update-switch");
    let loaded = openbutler_daemon::settings::load_settings(&dir).expect("the empty machine loads");
    assert!(
        openbutler_daemon::update::enabled(&loaded.store),
        "retrieval is on by default"
    );

    std::fs::write(dir.join("settings.yaml"), "updateEnabled: false\n").unwrap();
    let loaded = openbutler_daemon::settings::load_settings(&dir).expect("the switch loads");
    assert!(
        !openbutler_daemon::update::enabled(&loaded.store),
        "`updateEnabled: false` turns retrieval off"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
