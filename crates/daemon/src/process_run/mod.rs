//! Running one external command to completion under a deadline.
//!
//! The autostart, sandbox-probe, and platform-detection paths shell
//! out to small system tools (`systemctl`, `reg`, `docker info`, …).
//! A wedged daemon or a hung bus used to block the calling dispatch
//! thread forever, because `Command::output` has no timeout. This
//! module is the one place those calls go through: spawn, wait on a
//! helper thread (so piped output is still drained concurrently),
//! and kill the process tree if the deadline passes.

use std::io;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::process::ExitStatus;
use std::process::{Child, Command, Output};
use std::sync::mpsc;
use std::time::Duration;

/// How long to wait for a killed process to actually exit before
/// giving up on it and letting its waiter thread finish detached.
const KILL_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
pub(crate) enum ProcessError {
    #[error("could not start {program}: {source}")]
    Spawn {
        program: String,
        #[source]
        source: io::Error,
    },
    #[error("{program} timed out after {timeout:?}")]
    Timeout { program: String, timeout: Duration },
    #[error("{program} failed while waiting: {source}")]
    Wait {
        program: String,
        #[source]
        source: io::Error,
    },
}

/// Runs `command` to completion, capturing its output, but kills it
/// once `timeout` passes. Like `Command::output`, stdout and stderr
/// are forced to pipes — a probe's chatter must never reach the
/// daemon's own console. The kill targets the spawned pid (its tree
/// on Windows), which is everything a probe command starts.
pub(crate) fn output_with_timeout(
    command: &mut Command,
    timeout: Duration,
) -> Result<Output, ProcessError> {
    command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    run_timed(command, timeout, |child| child.wait_with_output())
}

/// Runs `command` to completion and returns its exit status, under
/// the same deadline as [`output_with_timeout`]. Only the
/// sandbox-exec/bwrap probes need the status-only shape.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn status_with_timeout(
    command: &mut Command,
    timeout: Duration,
) -> Result<ExitStatus, ProcessError> {
    run_timed(command, timeout, |mut child| child.wait())
}

fn run_timed<T>(
    command: &mut Command,
    timeout: Duration,
    finish: impl FnOnce(Child) -> io::Result<T> + Send + 'static,
) -> Result<T, ProcessError>
where
    T: Send + 'static,
{
    let program = command.get_program().to_string_lossy().into_owned();
    let child = command.spawn().map_err(|source| ProcessError::Spawn {
        program: program.clone(),
        source,
    })?;
    let pid = child.id();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(finish(child));
    });
    match receiver.recv_timeout(timeout) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(source)) => Err(ProcessError::Wait { program, source }),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            kill_process_tree(pid);
            // Reap within the grace window so the waiter thread
            // finishes deterministically; past it the thread stays
            // detached and its send fails into the dropped receiver.
            let _ = receiver.recv_timeout(KILL_GRACE);
            Err(ProcessError::Timeout { program, timeout })
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(ProcessError::Wait {
            program,
            source: io::Error::other("the waiter thread ended early"),
        }),
    }
}

/// Terminates the spawned process and, on Windows, its tree — the
/// same best-effort kill the shell runner uses for its own children.
fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-9", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = pid;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;
    use std::process::Stdio;
    use std::time::Instant;

    #[cfg(windows)]
    fn quick_command() -> Command {
        let mut command = Command::new("cmd");
        command.args(["/c", "ver"]).stdout(Stdio::piped());
        command
    }

    #[cfg(not(windows))]
    fn quick_command() -> Command {
        let mut command = Command::new("true");
        command.stdout(Stdio::piped());
        command
    }

    #[cfg(windows)]
    fn sleep_command() -> Command {
        // `timeout.exe` refuses redirected stdin; a ping loop is the
        // portable Windows sleep.
        let mut command = Command::new("cmd");
        command.args(["/c", "ping", "-n", "31", "127.0.0.1"]);
        command
    }

    #[cfg(not(windows))]
    fn sleep_command() -> Command {
        let mut command = Command::new("sleep");
        command.arg("30");
        command
    }

    #[test]
    fn a_quick_command_completes_with_its_output() {
        let output = output_with_timeout(&mut quick_command(), Duration::from_secs(10))
            .expect("the quick probe command");
        assert!(output.status.success());
    }

    #[test]
    fn a_command_past_its_deadline_is_killed_and_reported() {
        let started = Instant::now();
        let error = output_with_timeout(&mut sleep_command(), Duration::from_millis(100))
            .expect_err("the sleeping command must time out");
        assert!(
            matches!(error, ProcessError::Timeout { .. }),
            "expected a timeout, got {error:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the deadline was not enforced promptly: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_missing_program_is_a_spawn_error_with_its_name() {
        let mut command = Command::new("openbutler-definitely-missing-binary-xyz");
        let error = output_with_timeout(&mut command, Duration::from_secs(5))
            .expect_err("a missing program cannot spawn");
        match error {
            ProcessError::Spawn { program, .. } => {
                assert_eq!(program, "openbutler-definitely-missing-binary-xyz");
            }
            other => panic!("expected a spawn error, got {other:?}"),
        }
    }
}
