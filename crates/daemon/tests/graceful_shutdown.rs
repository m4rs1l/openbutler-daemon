#![allow(clippy::unwrap_used, clippy::expect_used)]
//! SIGTERM must reach the same drain Ctrl+C reaches: the host stops itself,
//! records `host.stopped`, and exits 0.
//!
//! Before the shutdown door existed, the default action for SIGTERM killed
//! the process outright - no drain, no log line, a signal exit - which is
//! exactly what `systemctl stop` or a plain `kill` would see. This test
//! sends a real SIGTERM to a real daemon and pins both halves of the
//! graceful answer: the clean exit status and the `host.stopped` record.
//!
//! Windows console-close/logoff events cannot be delivered to another
//! process from a test (there is no cross-process sender for
//! `CTRL_CLOSE_EVENT`); that branch is compile-verified by the Windows CI
//! job and covered by the shared drain code the Unix test exercises.

#[cfg(unix)]
#[test]
fn sigterm_drains_the_host_and_exits_cleanly() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let data = std::env::temp_dir().join(format!("ob-sigterm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(&data).unwrap();

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_openbutlerd"))
        .arg("run")
        .env("OPENBUTLER_DATA_DIR", &data)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    // Boot plus settle: pipe, schedule pump and first allocations must be
    // up before the signal arrives, or the default action would answer it.
    std::thread::sleep(Duration::from_millis(2_000));
    assert!(
        child.try_wait().unwrap().is_none(),
        "the daemon died during warm-up"
    );

    let sent = std::process::Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success(), "kill -TERM must reach the child");

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the daemon ignored SIGTERM for 10 s");
        }
        std::thread::sleep(Duration::from_millis(50));
    };

    assert!(
        status.success(),
        "SIGTERM must end in a clean exit, got {status:?}"
    );

    let log = std::fs::read_to_string(data.join("logs").join("openbutler.log")).unwrap_or_default();
    assert!(
        log.contains("host.stopped"),
        "the drain must reach host.stopped; log tail: {}",
        log.chars().rev().take(300).collect::<String>()
    );

    let _ = std::fs::remove_dir_all(&data);
}
