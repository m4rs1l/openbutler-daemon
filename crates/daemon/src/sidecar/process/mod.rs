//! Spawning the child process, and the writer that owns its stdin.
//!
//! Orphan discipline, in layers: closing stdin makes the sidecar exit on
//! its own (the portable rule on every platform), `kill_on_drop` covers a
//! dropped writer, and the hard per-platform guards (Windows Job Object,
//! Linux PDEATHSIG) are pending the workspace `unsafe_code = "forbid"`
//! decision.

use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

use super::{DoorConfig, DoorError};

/// How much of the child's stderr the door keeps for diagnosis. A
/// crashed Node process explains itself here ("JavaScript heap out of
/// memory", a stack trace, a missing module); throwing that away made
/// every death unexplained.
const TAIL_BYTES: usize = 8 * 1024;

/// How long one stdin write may take before it counts as wedged. A
/// healthy sidecar drains its stdin continuously, so even a
/// pipe-buffer-sized command lands at once; a child that stopped
/// reading is detected (and killed by the caller) within this bound
/// instead of holding the writer lock forever.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// The shared kill/wait handle for the child. It lives apart from
/// the stdin writer so a kill never queues behind a wedged write:
/// the door clones this handle out of its own slot and locks only
/// this mutex to kill or reap.
pub(crate) type ChildHandle = Arc<tokio::sync::Mutex<Child>>;

pub(crate) struct ChildWriter {
    stdin: Option<BufWriter<ChildStdin>>,
    child: ChildHandle,
    write_timeout: Duration,
}

impl ChildWriter {
    pub(crate) async fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "sidecar stdin is closed",
            ));
        };
        let timeout = self.write_timeout;
        tokio::time::timeout(timeout, async {
            stdin.write_all(line.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
            stdin.flush().await
        })
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "writing to the sidecar stdin timed out",
            )
        })?
    }

    pub(crate) fn close_stdin(&mut self) {
        self.stdin = None;
    }

    /// A cloneable handle for killing/reaping the child without
    /// holding the stdin writer.
    pub(crate) fn child_handle(&self) -> ChildHandle {
        Arc::clone(&self.child)
    }

    pub(crate) async fn wait(&self) -> std::io::Result<std::process::ExitStatus> {
        self.child.lock().await.wait().await
    }

    pub(crate) async fn kill(&self) -> std::io::Result<()> {
        self.child.lock().await.kill().await
    }
}

/// Start `node <script>` with a minimal environment: only what the
/// contract allows (PATH/HOME, SystemRoot on Windows) plus the door's
/// own extras — the sidecar never inherits the daemon's full environment.
pub(crate) async fn spawn(
    config: &DoorConfig,
    stderr_tail: Arc<Mutex<String>>,
) -> Result<(ChildWriter, ChildStdout), DoorError> {
    if let Ok(mut tail) = stderr_tail.lock() {
        tail.clear();
    }
    let mut command = Command::new(&config.node_program);
    for flag in &config.node_args {
        command.arg(flag);
    }
    command.arg(&config.script);
    command.env_clear();
    command.env(
        "PATH",
        std::env::var("PATH").unwrap_or_else(|_| String::from("/usr/bin:/bin")),
    );
    if let Ok(home) = std::env::var("HOME") {
        command.env("HOME", home);
    }
    #[cfg(windows)]
    {
        if let Ok(system_root) = std::env::var("SystemRoot") {
            command.env("SystemRoot", system_root);
        }
    }
    for (key, value) in config.child_env() {
        command.env(key, value);
    }
    command.stdin(Stdio::piped());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.kill_on_drop(true);
    #[cfg(windows)]
    {
        // tokio's Command has `creation_flags` natively on Windows.
        command.creation_flags(0x08000000);
    }

    let mut child = command.spawn().map_err(|error| {
        DoorError::SpawnFailed(format!("{}: {error}", config.node_program.display()))
    })?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| DoorError::SpawnFailed("stdin pipe missing".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| DoorError::SpawnFailed("stdout pipe missing".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| DoorError::SpawnFailed("stderr pipe missing".into()))?;
    tokio::spawn(drain_stderr(stderr, stderr_tail));

    Ok((
        ChildWriter {
            stdin: Some(BufWriter::new(stdin)),
            child: Arc::new(tokio::sync::Mutex::new(child)),
            write_timeout: WRITE_TIMEOUT,
        },
        stdout,
    ))
}

/// Keep the child's stderr flowing — a full pipe would freeze the
/// sidecar — and keep the newest bytes so the next failure can say why.
async fn drain_stderr(mut stderr: ChildStderr, tail: Arc<Mutex<String>>) {
    let mut chunk = [0u8; 4096];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(read) => push_tail(&tail, &chunk[..read]),
        }
    }
}

/// Append to the bounded tail, keeping the newest text.
fn push_tail(tail: &Mutex<String>, bytes: &[u8]) {
    let Ok(mut guard) = tail.lock() else {
        return;
    };
    guard.push_str(&String::from_utf8_lossy(bytes));
    if guard.len() > TAIL_BYTES {
        let mut cut = guard.len() - TAIL_BYTES;
        while cut < guard.len() && !guard.is_char_boundary(cut) {
            cut += 1;
        }
        *guard = guard[cut..].to_owned();
    }
}

/// The tail as one trimmed string, or `None` when the child said
/// nothing.
pub(crate) fn tail_text(tail: &Mutex<String>) -> Option<String> {
    let guard = tail.lock().ok()?;
    let text = guard.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_owned())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    #[cfg(windows)]
    fn sleeper() -> Command {
        let mut command = Command::new("ping");
        command.args(["-n", "31", "127.0.0.1"]);
        command
    }

    #[cfg(not(windows))]
    fn sleeper() -> Command {
        let mut command = Command::new("sleep");
        command.arg("30");
        command
    }

    #[tokio::test]
    async fn a_write_to_a_child_that_never_reads_times_out() {
        let mut command = sleeper();
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn().expect("the sleeper spawns");
        let stdin = child.stdin.take().expect("stdin was piped");
        let mut writer = ChildWriter {
            stdin: Some(BufWriter::new(stdin)),
            child: Arc::new(tokio::sync::Mutex::new(child)),
            write_timeout: Duration::from_millis(100),
        };
        // Far larger than any pipe buffer: only a reading child
        // could ever accept this line.
        let line = "x".repeat(1 << 20);
        let started = std::time::Instant::now();
        let error = writer
            .write_line(&line)
            .await
            .expect_err("a wedged stdin must time out, not hang");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the write deadline was not enforced promptly: {:?}",
            started.elapsed()
        );
        let _ = writer.kill().await;
    }
}
