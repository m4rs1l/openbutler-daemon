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
}

impl Default for StartLockOptions {
    fn default() -> Self {
        Self {
            wait: Duration::from_secs(30),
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

/// Acquires the OS lock, waiting for a starting host when necessary.
pub async fn acquire_with(data_dir: &Path, options: StartLockOptions) -> Result<StartLock, String> {
    std::fs::create_dir_all(data_dir).map_err(|error| {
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
                if let Some(pid) = host_pid(data_dir).await {
                    return Err(format!(
                        "An OpenButler host is already running (pid {pid})."
                    ));
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(
                        "Another OpenButler host is still starting. Retry after its startup finishes."
                            .to_owned(),
                    );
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
