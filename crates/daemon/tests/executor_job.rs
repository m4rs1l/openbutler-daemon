//! The origin's job runner against a scripted fake daemon (faz8b task3):
//! a real local shell job runs end to end, cancel kills the tree, the
//! offer timeout kills, a late cancel never produces a second terminal
//! result, and the origin's state dir is refused before any spawn.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;
use std::time::Duration;

use common::{bind_pipe, handshake, parse, temp_data_dir, wait_connected, write_credential};
use openbutler_daemon::config;
use openbutler_daemon::executor::dial_and_subscribe;
use openbutler_protocol::envelope::DaemonRequest;
use openbutler_protocol::job::{
    JOB_CANCEL, JOB_OFFER, JOB_OUTPUT, JOB_RESULT, JobOffer, JobOutput, JobResult,
};
use serde_json::json;

const READ_TIMEOUT: Duration = Duration::from_secs(10);
const TOKEN: &str = "synthetic-session-token";

/// A long-running command, per platform (the shell the origin resolves).
#[cfg(windows)]
const LONG_SLEEP: &str = "ping -n 30 127.0.0.1 >nul";
#[cfg(unix)]
const LONG_SLEEP: &str = "sleep 30";

/// A command that would write `marker` a few seconds later: if the
/// whole tree dies on cancel, the marker never appears.
#[cfg(windows)]
fn slow_marker(marker: &Path) -> String {
    format!(
        "ping -n 4 127.0.0.1 >nul && echo x > \"{}\"",
        marker.display()
    )
}
#[cfg(unix)]
fn slow_marker(marker: &Path) -> String {
    format!("sleep 3 && touch \"{}\"", marker.display())
}

/// One offer frame, byte-matching how the daemon's remote backend
/// builds it: flattened camelCase payload, the job id as the frame id.
fn offer_frame(offer: &JobOffer) -> Vec<u8> {
    let value = serde_json::to_value(offer).expect("offer encodes");
    let mut frame = DaemonRequest::new(&offer.job_id, JOB_OFFER);
    frame.payload = value.as_object().expect("offer is an object").clone();
    let mut bytes = serde_json::to_vec(&frame).expect("frame encodes");
    bytes.push(b'\n');
    bytes
}

fn cancel_frame(job_id: &str) -> Vec<u8> {
    let frame = DaemonRequest::new(job_id, JOB_CANCEL);
    let mut bytes = serde_json::to_vec(&frame).expect("frame encodes");
    bytes.push(b'\n');
    bytes
}

fn offer(job_id: &str, command: &str, workspace: &Path, timeout_seconds: u64) -> JobOffer {
    let input = json!({ "command": command });
    JobOffer {
        job_id: job_id.to_owned(),
        session_id: "ses-TEST000001".to_owned(),
        seq: 0,
        tool: "execute_command".to_owned(),
        fingerprint: openbutler_daemon::auto_review::approvals::fingerprint(
            "execute_command",
            &input,
            &workspace.display().to_string(),
        ),
        input,
        cwd: None,
        workspace_root: workspace.display().to_string(),
        timeout_seconds,
        account: "usr-TEST000001".to_owned(),
    }
}

/// Everything the fake saw until (and including) the terminal result.
struct Collected {
    outputs: Vec<JobOutput>,
    result: JobResult,
}

/// Reads frames until the job's terminal result arrives.
async fn collect_until_result(door: &mut common::TestDoor) -> Collected {
    let mut outputs = Vec::new();
    let result = loop {
        let bytes = tokio::time::timeout(READ_TIMEOUT, door.recv_frame())
            .await
            .expect("a frame arrives while the job runs")
            .expect("the door stays open");
        let request = parse(bytes);
        match request.action.as_str() {
            JOB_OUTPUT => {
                let output: JobOutput =
                    serde_json::from_value(serde_json::Value::Object(request.payload))
                        .expect("an output frame");
                outputs.push(output);
            }
            JOB_RESULT => {
                break serde_json::from_value::<JobResult>(serde_json::Value::Object(
                    request.payload,
                ))
                .expect("a result frame");
            }
            other => panic!("unexpected frame from the origin: {other}"),
        }
    };
    Collected { outputs, result }
}

/// The shared setup: a temp origin with a credential and a fake daemon
/// door. The workspace sits BESIDE the data dir (never inside it - the
/// self-protected set owns the data dir, exactly as in production).
fn origin(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = temp_data_dir(tag);
    write_credential(&dir, TOKEN);
    let workspace = std::env::temp_dir().join(format!("ob-test-{tag}-ws-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).expect("workspace");
    (dir, workspace)
}

#[tokio::test]
async fn a_real_local_job_runs_end_to_end() {
    let (dir, workspace) = origin("job-e2e");
    let origin_id = config::machine_id(&dir);
    let endpoint = openbutler_daemon::server::socket::endpoint_for(&dir);
    let listener = bind_pipe(&endpoint).await;

    // A line long enough to split into several bounded chunks.
    let long_line = format!("echo {}", "x".repeat(7000));
    let workspace_fake = workspace.clone();
    let fake = tokio::spawn(async move {
        let mut door = wait_connected(listener).await;
        handshake(&mut door, TOKEN, &origin_id).await;

        door.send_frame(&offer_frame(&offer(
            "job-e2e-1",
            "echo hello",
            &workspace_fake,
            15,
        )))
        .await;
        let hello = collect_until_result(&mut door).await;

        door.send_frame(&offer_frame(&offer(
            "job-e2e-2",
            &long_line,
            &workspace_fake,
            15,
        )))
        .await;
        let long = collect_until_result(&mut door).await;
        (hello, long)
    });

    let dial_dir = dir.clone();
    let dial = tokio::spawn(async move { dial_and_subscribe(&dial_dir).await });
    let (hello, long) = fake.await.expect("the fake ran");
    dial.abort();
    let _ = dial.await;

    // Job one: one ordered result, exit0, the captured line inside.
    let text: String = hello
        .outputs
        .iter()
        .filter(|output| output.stream == "stdout")
        .map(|output| output.chunk.as_str())
        .collect();
    assert!(text.contains("hello"), "stdout travels: {text:?}");
    assert_eq!(
        hello.result.state, "finished",
        "exit0 finishes: {:?}",
        hello.result
    );
    assert_eq!(hello.result.exit_code, Some(0), "the process exit code");
    let mut previous: Option<u64> = None;
    for output in &hello.outputs {
        if let Some(seen) = previous {
            assert!(
                output.seq > seen,
                "seq is monotonic: {seen} then {}",
                output.seq
            );
        }
        previous = Some(output.seq);
        assert!(
            output.chunk.len() <= 4096,
            "chunks stay bounded: {} bytes",
            output.chunk.len()
        );
    }

    // Job two: the long line splits into multiple bounded chunks.
    assert!(
        long.outputs.len() >= 2,
        "a7000-char line splits: {} chunk(s)",
        long.outputs.len()
    );
    for output in &long.outputs {
        assert!(output.chunk.len() <= 4096, "bounded chunk");
    }
    assert_eq!(long.result.state, "finished", "the long job finishes");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cancel_mid_run_kills_the_whole_tree() {
    let (dir, workspace) = origin("job-cancel");
    let origin_id = config::machine_id(&dir);
    let endpoint = openbutler_daemon::server::socket::endpoint_for(&dir);
    let listener = bind_pipe(&endpoint).await;
    let marker = workspace.join("marker.txt");
    let command = slow_marker(&marker);

    let fake = tokio::spawn(async move {
        let mut door = wait_connected(listener).await;
        handshake(&mut door, TOKEN, &origin_id).await;

        door.send_frame(&offer_frame(&offer(
            "job-cancel-1",
            &command,
            &workspace,
            30,
        )))
        .await;
        // Let the tree start, then cancel it.
        tokio::time::sleep(Duration::from_millis(500)).await;
        door.send_frame(&cancel_frame("job-cancel-1")).await;
        collect_until_result(&mut door).await
    });

    let dial_dir = dir.clone();
    let dial = tokio::spawn(async move { dial_and_subscribe(&dial_dir).await });
    let collected = fake.await.expect("the fake ran");
    dial.abort();
    let _ = dial.await;
    assert_eq!(
        collected.result.state, "cancelled",
        "cancel answers cancelled: {:?}",
        collected.result
    );

    // The killed tree never reached the marker: no orphan survived.
    tokio::time::sleep(Duration::from_millis(4500)).await;
    assert!(
        !marker.exists(),
        "the whole tree died - the marker was never written"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn timeout_kills_the_offer_deadline() {
    let (dir, workspace) = origin("job-timeout");
    let origin_id = config::machine_id(&dir);
    let endpoint = openbutler_daemon::server::socket::endpoint_for(&dir);
    let listener = bind_pipe(&endpoint).await;

    let fake = tokio::spawn(async move {
        let mut door = wait_connected(listener).await;
        handshake(&mut door, TOKEN, &origin_id).await;
        door.send_frame(&offer_frame(&offer(
            "job-timeout-1",
            LONG_SLEEP,
            &workspace,
            1,
        )))
        .await;
        collect_until_result(&mut door).await
    });

    let started = std::time::Instant::now();
    let dial_dir = dir.clone();
    let dial = tokio::spawn(async move { dial_and_subscribe(&dial_dir).await });
    let collected = fake.await.expect("the fake ran");
    dial.abort();
    let _ = dial.await;
    assert_eq!(
        collected.result.state, "timed_out",
        "the offer deadline kills: {:?}",
        collected.result
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the kill is prompt, not the full sleep"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_late_cancel_after_the_result_is_ignored() {
    let (dir, workspace) = origin("job-late-cancel");
    let origin_id = config::machine_id(&dir);
    let endpoint = openbutler_daemon::server::socket::endpoint_for(&dir);
    let listener = bind_pipe(&endpoint).await;

    let fake = tokio::spawn(async move {
        let mut door = wait_connected(listener).await;
        handshake(&mut door, TOKEN, &origin_id).await;
        door.send_frame(&offer_frame(&offer(
            "job-late-1",
            "echo quick",
            &workspace,
            15,
        )))
        .await;
        let collected = collect_until_result(&mut door).await;
        assert_eq!(collected.result.state, "finished", "the quick job runs");

        // The terminal result already closed the job: a late cancel
        // must not produce a second one (exactly one per job).
        door.send_frame(&cancel_frame("job-late-1")).await;
        let extra = tokio::time::timeout(Duration::from_millis(1500), door.recv_frame()).await;
        assert!(
            extra.is_err(),
            "no second terminal frame after the result: {extra:?}"
        );
        collected
    });

    let dial_dir = dir.clone();
    let dial = tokio::spawn(async move { dial_and_subscribe(&dial_dir).await });
    let _collected = fake.await.expect("the fake ran");
    dial.abort();
    let _ = dial.await;

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_origin_state_dir_is_refused() {
    let (dir, workspace) = origin("job-state");
    let origin_id = config::machine_id(&dir);
    let endpoint = openbutler_daemon::server::socket::endpoint_for(&dir);
    let listener = bind_pipe(&endpoint).await;
    let state_dir = dir.display().to_string();

    let fake = tokio::spawn(async move {
        let mut door = wait_connected(listener).await;
        handshake(&mut door, TOKEN, &origin_id).await;
        let mut framed = offer_frame(&offer("job-state-1", "echo never", &workspace, 15));
        // The cwd names the origin's own state dir.
        let mut request: DaemonRequest =
            serde_json::from_slice(&framed[..framed.len() - 1]).expect("frame parses");
        request
            .payload
            .insert("cwd".to_owned(), serde_json::Value::String(state_dir));
        framed = serde_json::to_vec(&request).expect("frame encodes");
        framed.push(b'\n');
        door.send_frame(&framed).await;
        collect_until_result(&mut door).await
    });

    let dial_dir = dir.clone();
    let dial = tokio::spawn(async move { dial_and_subscribe(&dial_dir).await });
    let collected = fake.await.expect("the fake ran");
    dial.abort();
    let _ = dial.await;
    assert_eq!(
        collected.result.state, "failed",
        "a state cwd fails: {:?}",
        collected.result
    );
    assert_eq!(
        collected.result.error.as_deref(),
        Some(openbutler_daemon::self_protected::REFUSAL),
        "the self-protected refusal travels verbatim"
    );
    assert!(
        collected.outputs.is_empty(),
        "the refused job never ran: {} output frame(s)",
        collected.outputs.len()
    );

    let _ = std::fs::remove_dir_all(&dir);
}
