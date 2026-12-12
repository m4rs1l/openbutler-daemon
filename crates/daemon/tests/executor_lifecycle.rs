//! The origin executor's local lifecycle over the real binary
//! (faz8b task1): the serve holds the lock, status tells the truth
//! from the lock (never from a reused pid), shutdown signals only a
//! live `openbutlerd`, and a crashed serve leaves nothing stale —
//! the kernel releases the lock with the process.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::temp_data_dir;
use openbutler_daemon::executor::{self, LifecycleStatus};

fn spawn_serve(dir: &Path) -> Child {
    // The serve dials now (faz8b task2): give it a credential and a
    // door that answers the handshake, then holds the pump open so the
    // pid file stays readable as Running.
    common::write_credential(dir, "synthetic-session-token");
    let endpoint = openbutler_daemon::server::socket::endpoint_for(dir);
    let origin = openbutler_daemon::config::machine_id(dir);
    let (bound_tx, bound_rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("the fake runtime");
        runtime.block_on(async move {
            let listener = common::bind_pipe(&endpoint).await;
            let _ = bound_tx.send(());
            let mut door = common::wait_connected(listener).await;
            common::handshake(&mut door, "synthetic-session-token", &origin).await;
            // The serve pumps until the door closes; the kill below is
            // what closes it, so this thread exits with the serve.
            while door.recv_frame().await.is_some() {}
        });
    });
    bound_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the fake binds the door");
    Command::new(env!("CARGO_BIN_EXE_openbutlerd"))
        .arg("executor")
        .env("OPENBUTLER_DATA_DIR", dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the serve")
}

fn run_mode(dir: &Path, mode: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_openbutlerd"))
        .args(["executor", mode])
        .env("OPENBUTLER_DATA_DIR", dir)
        .output()
        .expect("run the mode")
}

fn wait_for_status(dir: &Path, want_running: bool) -> LifecycleStatus {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = executor::status(dir);
        let running = matches!(status, LifecycleStatus::Running(_));
        if running == want_running {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "status never reached running={want_running}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_serve_holds_the_lock_and_a_second_one_refuses() {
    let dir = temp_data_dir("executor-serve");
    let mut first = spawn_serve(&dir);
    let status = wait_for_status(&dir, true);
    let LifecycleStatus::Running(pid) = status else {
        panic!("the serve reports running");
    };
    assert_eq!(
        u64::from(first.id()),
        pid,
        "the pid inside the lock is the serve's own"
    );

    // A second serve refuses with the fixed sentence and never takes
    // the lock the first one holds.
    let second = run_mode(&dir, "--status");
    assert_eq!(second.status.code(), Some(0), "status answers while held");
    let refused = Command::new(env!("CARGO_BIN_EXE_openbutlerd"))
        .arg("executor")
        .env("OPENBUTLER_DATA_DIR", &dir)
        .output()
        .expect("second serve");
    assert_ne!(refused.status.code(), Some(0), "the second serve refuses");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("already running"),
        "the fixed sentence: {:?}",
        String::from_utf8_lossy(&refused.stderr)
    );

    first.kill().expect("kill the serve");
    let _ = first.wait();
    wait_for_status(&dir, false);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn status_and_shutdown_answer_the_cli_relay_verbs() {
    let dir = temp_data_dir("executor-shutdown");
    let mut serve = spawn_serve(&dir);
    wait_for_status(&dir, true);

    let stopped = run_mode(&dir, "--shutdown");
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    assert!(
        String::from_utf8_lossy(&stopped.stdout).contains("stopped"),
        "{:?}",
        String::from_utf8_lossy(&stopped.stdout)
    );
    let _ = serve.wait();
    wait_for_status(&dir, false);

    // A second shutdown is a clean "not running" with the not-running
    // exit code — never an error, never a signal to a reused pid.
    let again = run_mode(&dir, "--shutdown");
    assert_eq!(again.status.code(), Some(2), "{again:?}");
    assert!(
        String::from_utf8_lossy(&again.stdout).contains("not running"),
        "{:?}",
        String::from_utf8_lossy(&again.stdout)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_stale_lock_file_reads_as_stopped_and_is_never_signaled() {
    let dir = temp_data_dir("executor-stale");
    // A crashed serve's leftovers: the pid file claims a pid, but the
    // process behind it is gone (and even a reused pid fails the
    // name check).
    std::fs::write(dir.join("executor.pid"), "999999999\n").expect("stale file");
    let status = executor::status(&dir);
    assert_eq!(
        status,
        LifecycleStatus::Stopped,
        "the lock is the truth, the pid inside is display only"
    );
    let shutdown = run_mode(&dir, "--shutdown");
    assert_eq!(
        shutdown.status.code(),
        Some(2),
        "a stale pid is never signaled: {shutdown:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn executor_binary_reports_its_own_name_and_version() {
    let out = Command::new(env!("CARGO_BIN_EXE_openbutler-executor"))
        .arg("--version")
        .output()
        .expect("run executor --version");
    assert!(out.status.success(), "exit {:?}", out.status);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.starts_with("openbutler-executor "),
        "the standalone binary names itself: {text}"
    );
}

#[test]
fn executor_binary_status_on_clean_dir_exits_2() {
    let dir = temp_data_dir("executor-bin-status");
    let out = Command::new(env!("CARGO_BIN_EXE_openbutler-executor"))
        .arg("--status")
        .env("OPENBUTLER_DATA_DIR", &dir)
        .output()
        .expect("run executor --status");
    assert_eq!(out.status.code(), Some(2), "clean dir reads stopped");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("not running"), "stopped sentence: {text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn jobs_state_records_running_jobs_for_the_serve_pid() {
    use openbutler_daemon::executor::lifecycle::{jobs_running, write_jobs_state};
    let dir = temp_data_dir("executor-jobs-state");
    write_jobs_state(&dir, &["job-1".to_owned()]).expect("state writes");
    std::fs::write(
        dir.join("executor.pid"),
        format!("{}\n", std::process::id()),
    )
    .expect("pid file");
    assert_eq!(jobs_running(&dir), vec!["job-1".to_owned()]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn jobs_state_from_a_dead_pid_reads_idle() {
    use openbutler_daemon::executor::lifecycle::jobs_running;
    let dir = temp_data_dir("executor-jobs-stale");
    std::fs::write(
        dir.join("executor-jobs.json"),
        r#"{"pid":999999999,"jobs":["job-1"]}"#,
    )
    .expect("stale state");
    std::fs::write(dir.join("executor.pid"), "999999999\n").expect("pid file");
    assert!(jobs_running(&dir).is_empty(), "a dead serve is never busy");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_standalone_binary_serves_status_and_shutdown() {
    let dir = temp_data_dir("executor-bin-serve");
    common::write_credential(&dir, "synthetic-session-token");
    let endpoint = openbutler_daemon::server::socket::endpoint_for(&dir);
    let origin = openbutler_daemon::config::machine_id(&dir);
    let (bound_tx, bound_rx) = std::sync::mpsc::channel::<()>();
    let fake = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("the fake runtime");
        runtime.block_on(async move {
            let listener = common::bind_pipe(&endpoint).await;
            let _ = bound_tx.send(());
            let mut door = common::wait_connected(listener).await;
            common::handshake(&mut door, "synthetic-session-token", &origin).await;
            while door.recv_frame().await.is_some() {}
        });
    });
    bound_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the fake binds the door");
    let mut child = Command::new(env!("CARGO_BIN_EXE_openbutler-executor"))
        .env("OPENBUTLER_DATA_DIR", &dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the standalone serve");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if matches!(executor::status(&dir), LifecycleStatus::Running(_)) {
            break;
        }
        assert!(Instant::now() < deadline, "standalone serve comes up");
        std::thread::sleep(Duration::from_millis(50));
    }
    let shutdown = Command::new(env!("CARGO_BIN_EXE_openbutler-executor"))
        .arg("--shutdown")
        .env("OPENBUTLER_DATA_DIR", &dir)
        .output()
        .expect("run standalone --shutdown");
    assert!(shutdown.status.success(), "shutdown verb: {shutdown:?}");
    // The verb asked; make sure the process is gone even where the
    // signal path is slow to land, then reap it without hanging.
    // (The signal path itself is pinned by the openbutlerd relay
    // test above; this test pins the standalone binary's verbs.)
    let _ = child.kill();
    let _ = child.wait();
    drop(fake);
    let _ = std::fs::remove_dir_all(&dir);
}
