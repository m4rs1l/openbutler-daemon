//! The update pipeline against a loopback release server: real requests,
//! real digests, zero internet (the same rule the catalog transport
//! follows - a test that reaches the network fails on someone else's box).

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::temp_data_dir;
use openbutler_daemon::update::{Outcome, asset_name, check_once};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Serves the three endpoints the check reads - the release index, the
/// chosen asset and `SHA256SUMS` - and returns the index root.
async fn serve_release(tag: &str, bundle: &[u8], digest: String) -> String {
    serve_release_with(tag, bundle, digest, usize::MAX).await
}

/// The same server, but the asset endpoint dies after `serve_asset`
/// successful answers - a reuse test proves no second retrieval happens
/// by making the retrieval itself impossible.
async fn serve_release_with(
    tag: &str,
    bundle: &[u8],
    digest: String,
    serve_asset: usize,
) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://{address}");
    let asset_url = format!("{base}/asset");
    let sums_url = format!("{base}/sums");
    let wanted = asset_name(tag.trim_start_matches('v'));
    let bundle = bundle.to_vec();
    let asset_served = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let asset_served_by_server = asset_served.clone();
    let release = serde_json::json!({
        "tag_name": tag,
        "assets": [
            { "name": wanted, "browser_download_url": asset_url },
            { "name": "SHA256SUMS", "browser_download_url": sums_url },
        ],
    });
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
            // The fake server enforces it too, so a client that forgets
            // the header fails here instead of in production.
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
            let (content_type, body): (&str, Vec<u8>) = match path.as_str() {
                "/releases/latest" => (
                    "application/json",
                    serde_json::to_vec(&release).unwrap_or_default(),
                ),
                "/asset" => {
                    let hits =
                        asset_served_by_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if hits >= serve_asset {
                        ("text/plain", b"asset gone".to_vec())
                    } else {
                        ("application/octet-stream", bundle.to_vec())
                    }
                }
                "/sums" => ("text/plain", digest.clone().into_bytes()),
                _ => ("text/plain", b"not found".to_vec()),
            };
            let status = if !has_user_agent {
                "403 Forbidden"
            } else if path == "/" {
                "404 Not Found"
            } else {
                "200 OK"
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&body).await;
            let _ = stream.shutdown().await;
        }
    });
    base
}

/// A one-file bundle the production release ships: gzipped tar holding
/// `openbutlerd` with the given bytes.
fn daemon_bundle(content: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    {
        let mut builder = tar::Builder::new(&mut encoder);
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(&mut header, "openbutlerd", content)
            .unwrap();
        builder.finish().unwrap();
    }
    encoder.finish().unwrap()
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

#[tokio::test]
async fn a_patch_release_is_downloaded_verified_and_staged() {
    let dir = temp_data_dir("update-patch");
    let bundle = daemon_bundle(b"the new daemon bytes");
    let wanted = asset_name("0.0.13");
    let sums = format!("{}  {wanted}\n", sha256_hex(&bundle));
    let base = serve_release("v0.0.13", &bundle, sums).await;

    let outcome = check_once(&dir, "0.0.12", &base).await;
    let Outcome::Staged { version, staged } = outcome else {
        panic!("expected a staged patch, got {outcome:?}");
    };
    assert_eq!(version, "0.0.13");
    assert!(staged.is_file(), "the staged bundle exists");
    assert_eq!(
        staged.file_name().unwrap(),
        "openbutlerd",
        "apply installs the extracted build, never the archive"
    );
    let directory = staged.parent().unwrap();
    let binary = directory.join("openbutlerd");
    assert!(
        binary.is_file(),
        "the bundle is already extracted for `daemon update`"
    );
    assert_eq!(
        std::fs::read(&binary).unwrap(),
        b"the new daemon bytes",
        "the extracted binary carries the new bytes"
    );
    assert!(
        directory.join("manifest.json").is_file(),
        "the manifest names the digest and source"
    );
    // The inbox heard it exactly once, through the producer API.
    assert_eq!(
        openbutler_daemon::notifications::unread_count(&dir, None),
        1,
        "one announcement"
    );
    // A second check of the same version must not grow the inbox.
    let again = check_once(&dir, "0.0.12", &base).await;
    assert!(matches!(again, Outcome::Staged { .. }));
    assert_eq!(
        openbutler_daemon::notifications::unread_count(&dir, None),
        1,
        "deduped per version"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The second pass of the same version reuses what the first staged:
/// the asset endpoint is killed after the first retrieval, so a check
/// that retrieves again fails the digest and stages nothing - only a
/// reuse can still answer `Staged`.
#[tokio::test]
async fn a_second_check_of_the_same_version_reuses_the_staging() {
    let dir = temp_data_dir("update-reuse");
    let bundle = daemon_bundle(b"the new daemon bytes");
    let wanted = asset_name("0.0.13");
    let sums = format!("{}  {wanted}\n", sha256_hex(&bundle));
    let base = serve_release_with("v0.0.13", &bundle, sums, 1).await;

    let first = check_once(&dir, "0.0.12", &base).await;
    assert!(
        matches!(first, Outcome::Staged { .. }),
        "the first pass retrieves and stages: {first:?}"
    );

    let second = check_once(&dir, "0.0.12", &base).await;
    let Outcome::Staged { version, staged } = second else {
        panic!("the second pass must reuse the staging without retrieving: {second:?}");
    };
    assert_eq!(version, "0.0.13");
    assert_eq!(
        staged.file_name().unwrap(),
        "openbutlerd",
        "the reused path is the extracted build"
    );
    assert!(staged.is_file());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_update_switch_defaults_to_on() {
    // Retrieve is on unless the operator switches it off; the YAML key is
    // `updateEnabled`, absent means on (the approved default).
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

#[tokio::test]
async fn a_minor_release_only_notifies() {
    let dir = temp_data_dir("update-minor");
    let base = serve_release("v0.1.0", b"never fetched", String::new()).await;

    let outcome = check_once(&dir, "0.0.12", &base).await;
    assert_eq!(
        outcome,
        Outcome::Available {
            version: "0.1.0".to_owned()
        }
    );
    assert!(
        !dir.join("updates").exists(),
        "an incompatible release is never fetched"
    );
    assert_eq!(
        openbutler_daemon::notifications::unread_count(&dir, None),
        1
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_running_version_is_up_to_date() {
    let dir = temp_data_dir("update-fresh");
    let base = serve_release("v0.0.12", b"same build", String::new()).await;

    let outcome = check_once(&dir, "0.0.12", &base).await;
    assert_eq!(outcome, Outcome::UpToDate);
    assert_eq!(
        openbutler_daemon::notifications::unread_count(&dir, None),
        0,
        "no news is no notification"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_checksum_mismatch_stages_nothing() {
    let dir = temp_data_dir("update-baddigest");
    let wanted = asset_name("0.0.13");
    // The line names the right file with the wrong digest.
    let sums = format!("{}  {wanted}\n", "0".repeat(64));
    let base = serve_release("v0.0.13", b"tampered bytes", sums).await;

    let outcome = check_once(&dir, "0.0.12", &base).await;
    assert!(
        matches!(outcome, Outcome::Skipped(_)),
        "a failed verification is a quiet skip: {outcome:?}"
    );
    assert!(
        !dir.join("updates").join("0.0.13").join(&wanted).exists(),
        "nothing verified ever sits where `daemon update` reads"
    );
    assert_eq!(
        openbutler_daemon::notifications::unread_count(&dir, None),
        0,
        "a bad download is not news"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_bundle_without_a_binary_stages_nothing() {
    // The digest is right, but the archive carries no daemon binary:
    // nothing extractable can ever be applied, so it never sits staged.
    let dir = temp_data_dir("update-noexe");
    let bundle = b"gzipped but not a bundle of this daemon";
    let wanted = asset_name("0.0.13");
    let sums = format!("{}  {wanted}\n", sha256_hex(bundle));
    let base = serve_release("v0.0.13", bundle, sums).await;

    let outcome = check_once(&dir, "0.0.12", &base).await;
    assert!(
        matches!(outcome, Outcome::Skipped(_)),
        "an unextractable bundle is a quiet skip: {outcome:?}"
    );
    assert!(
        !dir.join("updates").join("0.0.13").exists(),
        "the staging directory is rolled back"
    );
    assert_eq!(
        openbutler_daemon::notifications::unread_count(&dir, None),
        0,
        "a broken bundle is not news"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_switch_off_never_touches_the_network() {
    // `config update off` must short-circuit before any request: the
    // endpoint here is unreachable on purpose, so an outcome of
    // `Disabled` proves no connection was ever attempted (a request
    // would surface as Skipped - connection refused).
    let dir = temp_data_dir("update-disabled");
    std::fs::write(dir.join("settings.yaml"), "updateEnabled: false\n").unwrap();

    let outcome = check_once(&dir, "0.0.12", "http://127.0.0.1:9").await;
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
