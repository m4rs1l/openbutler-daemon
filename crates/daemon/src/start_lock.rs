//! One OS-owned lock per daemon data directory.
//!
//! The lock file stays in place; the operating system releases its exclusive
//! lock when the owning process exits or crashes. This removes stale-file
//! reclaim races and lets a contender distinguish a live host from a startup
//! that has not bound its endpoint yet.

use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom};
use std::path::Path;
use std::time::Duration;

use fs2::FileExt;
use serde_json::json;

/// How long a contender waits for a starting host.
pub struct StartLockOptions {
    pub wait: Duration,
    /// A handover (the update swap, a warm restart): the live host is
    /// expected to leave the lock, so the contender waits out its
    /// shutdown instead of reporting it as "already running".
    pub handover: bool,
}

impl Default for StartLockOptions {
    fn default() -> Self {
        Self {
            wait: Duration::from_secs(30),
            handover: false,
        }
    }
}

/// A held start lock. Closing the file releases the OS lock.
#[derive(Debug)]
pub struct StartLock {
    file: File,
}

impl Drop for StartLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Acquires the lock with the default startup deadline.
pub async fn acquire(data_dir: &Path) -> Result<StartLock, String> {
    acquire_with(data_dir, StartLockOptions::default()).await
}

/// Acquires the lock for a handover (the replacement host an update or a
/// warm restart spawned): the live host is leaving on purpose, so this
/// waits out its shutdown instead of refusing.
pub async fn acquire_handover(data_dir: &Path) -> Result<StartLock, String> {
    acquire_with(
        data_dir,
        StartLockOptions {
            handover: true,
            ..StartLockOptions::default()
        },
    )
    .await
}

/// Acquires the OS lock, waiting for a starting host when necessary.
pub async fn acquire_with(data_dir: &Path, options: StartLockOptions) -> Result<StartLock, String> {
    crate::config::ensure_private_dir(data_dir).map_err(|error| {
        format!(
            "Could not prepare the data directory {}: {error}",
            data_dir.display()
        )
    })?;
    let path = data_dir.join("daemon.start.lock");
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| format!("Could not open the start lock {}: {error}", path.display()))?;
    let deadline = tokio::time::Instant::now() + options.wait;

    loop {
        match file.try_lock_exclusive() {
            Ok(()) => {
                let token = uuid::Uuid::new_v4().to_string();
                let record = json!({
                    "pid": std::process::id(),
                    "startedAt": chrono::Utc::now().to_rfc3339(),
                    "token": token,
                });
                file.set_len(0).map_err(|error| {
                    format!("Could not reset the start lock {}: {error}", path.display())
                })?;
                file.seek(SeekFrom::Start(0)).map_err(|error| {
                    format!("Could not seek the start lock {}: {error}", path.display())
                })?;
                serde_json::to_writer(&mut file, &record).map_err(|error| {
                    format!("Could not write the start lock {}: {error}", path.display())
                })?;
                file.sync_all().map_err(|error| {
                    format!("Could not sync the start lock {}: {error}", path.display())
                })?;
                return Ok(StartLock { file });
            }
            Err(_) => {
                let live = host_pid(data_dir).await;
                if live.is_some() && !options.handover {
                    return Err(format!(
                        "An OpenButler host is already running (pid {}).",
                        live.unwrap_or_default()
                    ));
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(if options.handover {
                        "The previous host is still shutting down; it did not leave the start lock in time."
                            .to_owned()
                    } else {
                        "Another OpenButler host is still starting. Retry after its startup finishes."
                            .to_owned()
                    });
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// Asks a running host for its pid (the source's `getDaemonStatus`
/// inside the contention loop); `None` means nobody answers.
pub async fn host_pid(data_dir: &Path) -> Option<u32> {
    host_status(data_dir)
        .await?
        .get("pid")
        .and_then(serde_json::Value::as_u64)
        .map(|pid| pid as u32)
}

/// The running host's `status` answer as the wire carries it; `None` means
/// nobody answers.
pub async fn host_status(data_dir: &Path) -> Option<serde_json::Value> {
    use openbutler_protocol::endpoint::Endpoint;
    use openbutler_protocol::{
        DaemonRequest, DaemonResponse, FrameDecoder, MAX_DAEMON_FRAME_BYTES,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[cfg(windows)]
    type Stream = tokio::net::windows::named_pipe::NamedPipeClient;
    #[cfg(unix)]
    type Stream = tokio::net::UnixStream;

    async fn connect(endpoint: &Endpoint) -> Option<Stream> {
        #[cfg(windows)]
        if let Endpoint::NamedPipe(name) = endpoint {
            return tokio::net::windows::named_pipe::ClientOptions::new()
                .open(name)
                .ok();
        }
        #[cfg(unix)]
        if let Endpoint::UnixSocket(path) = endpoint {
            return tokio::net::UnixStream::connect(path).await.ok();
        }
        None
    }

    let endpoint = openbutler_protocol::endpoint::endpoint_for(data_dir);
    let mut stream = tokio::time::timeout(Duration::from_secs(1), connect(endpoint.target()))
        .await
        .ok()??;
    let request = serde_json::to_vec(&DaemonRequest::new(
        uuid::Uuid::new_v4().to_string(),
        "status",
    ))
    .ok()?;
    stream.write_all(&request).await.ok()?;
    stream.write_all(b"\n").await.ok()?;

    let mut decoder = FrameDecoder::new(MAX_DAEMON_FRAME_BYTES);
    let mut buffer = vec![0u8; 8192];
    loop {
        let read = tokio::time::timeout(Duration::from_secs(1), stream.read(&mut buffer))
            .await
            .ok()?
            .ok()?;
        if read == 0 {
            return None;
        }
        if let Some(frame) = decoder.append(&buffer[..read]).ok()?.into_iter().next() {
            let value: serde_json::Value = serde_json::from_slice(&frame).ok()?;
            let response: DaemonResponse = serde_json::from_value(value).ok()?;
            return match response {
                DaemonResponse::Success { result, .. } => Some(result),
                DaemonResponse::Failure { .. } => None,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    #[cfg(unix)]
    use super::*;

    /// A short path on purpose: macOS refuses unix sockets longer than
    /// 104 bytes, and the platform temp dir easily overshoots that.
    #[cfg(unix)]
    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::path::PathBuf::from("/tmp").join(format!(
            "ob-lock-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The OS lock exactly as a running host holds it.
    #[cfg(unix)]
    fn hold_lock(dir: &Path) -> std::fs::File {
        let path = dir.join("daemon.start.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .unwrap();
        file.try_lock_exclusive().unwrap();
        file
    }

    /// A live host answering `status` on this directory's pipe, so
    /// `host_pid` reports a running pid - the only condition that tells
    /// the modes apart.
    #[cfg(unix)]
    fn fake_live_host(dir: &Path) -> tokio::task::JoinHandle<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let endpoint = openbutler_protocol::endpoint::endpoint_for(dir);
        let path = match endpoint.target() {
            openbutler_protocol::endpoint::Endpoint::UnixSocket(path) => path.to_owned(),
            other => panic!("expected a unix pipe, got {other:?}"),
        };
        let listener = tokio::net::UnixListener::bind(path).unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buffer = vec![0u8; 2048];
                let _ = stream.read(&mut buffer).await;
                // The wire envelope carries the protocol version; without
                // it the response fails to decode and the caller sees
                // nobody home.
                let answer = format!(
                    "{{\"ok\":true,\"version\":{},\"id\":\"t\",\"result\":{{\"pid\":999999}}}}\n",
                    openbutler_protocol::DAEMON_PROTOCOL_VERSION
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        })
    }

    /// The fixture's envelope shape, pinned without any socket: the wire
    /// response must decode, and the version field is what makes it - a
    /// fixture without it reads as nobody home (the macOS red showed it).
    #[test]
    fn the_live_host_fixture_carries_the_version_field() {
        let good = serde_json::json!({
            "ok": true,
            "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
            "id": "t",
            "result": { "pid": 999999 }
        });
        let decoded = serde_json::from_value::<openbutler_protocol::DaemonResponse>(good)
            .expect("the versioned envelope decodes");
        assert!(matches!(
            decoded,
            openbutler_protocol::DaemonResponse::Success { .. }
        ));

        let without_version =
            serde_json::json!({ "ok": true, "id": "t", "result": { "pid": 999999 } });
        assert!(
            serde_json::from_value::<openbutler_protocol::DaemonResponse>(without_version).is_err(),
            "an unversioned answer is not a wire answer"
        );
    }

    /// A normal start refuses at once while a live host holds the lock:
    /// the rule for someone typing `daemon start` twice.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_normal_start_refuses_when_a_live_host_holds_the_lock() {
        let dir = temp_dir("fail-fast");
        let held = hold_lock(&dir);
        let host = fake_live_host(&dir);

        let error = acquire(&dir)
            .await
            .expect_err("the live host refuses a second start");
        assert!(
            error.contains("already running (pid 999999)"),
            "the refusal names the live host: {error}"
        );

        drop(held);
        let _ = host.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A handover waits instead of refusing: the update swap and the warm
    /// restart both arrive while the previous host is still leaving the
    /// lock - refusing aborts the swap right there.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_handover_waits_for_the_lock_instead_of_refusing() {
        let dir = temp_dir("handover");
        let held = hold_lock(&dir);
        let host = fake_live_host(&dir);

        let contender_dir = dir.clone();
        let contender = tokio::spawn(async move { acquire_handover(&contender_dir).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !contender.is_finished(),
            "the handover waits while the previous host holds the lock"
        );

        drop(held);
        let lock = contender
            .await
            .unwrap()
            .expect("the handover takes the lock once it is free");
        drop(lock);
        host.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
