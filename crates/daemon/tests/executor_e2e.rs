//! The spec's pinned proof (faz8b task4): a fake daemon drives a real
//! local job through the whole wire while the SHIPPED serve process
//! runs it - the credential read by the binary, the handshake on the
//! door, the offer executed by the real tool path, the frames back.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{temp_data_dir, write_credential};
use openbutler_daemon::executor::{self, LifecycleStatus};
use openbutler_protocol::envelope::DaemonRequest;
use openbutler_protocol::job::{
    JOB_CLASSIFY, JOB_OFFER, JOB_OUTPUT, JOB_RESULT, JobOffer, JobOutput, JobResult,
};
use serde_json::json;

const TOKEN: &str = "synthetic-session-token";
const SENTINEL: &str = "ship-e2e-42";

/// The lifecycle harness: the real binary in its serve mode.
fn spawn_serve(dir: &Path) -> Child {
    // The serve's stderr lands in a file the test can quote when the
    // exchange dies (a null sink once hid a whole CI failure class).
    let log = std::fs::File::create(dir.join("serve-stderr.log")).expect("serve log");
    let log_clone = log.try_clone().expect("serve log clone");
    Command::new(env!("CARGO_BIN_EXE_openbutlerd"))
        .arg("executor")
        .env("OPENBUTLER_DATA_DIR", dir)
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_clone))
        .spawn()
        .expect("spawn the serve")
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
            "status never reached running={want_running}; serve stderr: {}",
            std::fs::read_to_string(dir.join("serve-stderr.log")).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_shipped_serve_runs_a_real_job_end_to_end() {
    let dir = temp_data_dir("executor-e2e");
    write_credential(&dir, TOKEN);
    // The workspace sits beside the data dir (self-protected owns it).
    let workspace =
        std::env::temp_dir().join(format!("ob-test-executor-e2e-ws-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::write(workspace.join("hello.txt"), "hello from origin\n").expect("hello file");

    let origin_id = openbutler_daemon::config::machine_id(&dir);
    let endpoint = openbutler_daemon::server::socket::endpoint_for(&dir);

    // The fake daemon: bind first (signal), then handshake, then one
    // real job over the wire. All assertions live here; a panic in
    // this thread fails the test through the join below.
    let (bound_tx, bound_rx) = std::sync::mpsc::channel::<()>();
    let workspace_for_fake = workspace.clone();
    let fake = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("the fake runtime");
        runtime.block_on(async move {
            let listener = common::bind_pipe(&endpoint).await;
            let _ = bound_tx.send(());
            let mut door = common::wait_connected(listener).await;
            common::handshake(&mut door, TOKEN, &origin_id).await;

            // The classify probe first: the shipped serve answers it
            // from its own catalog scope hooks (inside the workspace).
            let mut probe = DaemonRequest::new("probe-e2e-1", JOB_CLASSIFY);
            probe.payload = json!({
                "tool": "execute_command",
                "input": { "command": "echo classify-me" },
                "workspaceRoot": workspace_for_fake.display().to_string(),
                "account": "usr-TEST000001",
                "sessionId": "ses-TEST000001",
            })
            .as_object()
            .expect("probe object")
            .clone();
            let mut probe_bytes = serde_json::to_vec(&probe).expect("probe encodes");
            probe_bytes.push(b'\n');
            door.send_frame(&probe_bytes).await;
            let answer_frame = tokio::time::timeout(Duration::from_secs(15), door.recv_frame())
                .await
                .expect("the classify probe answers while the serve runs")
                .expect("the door stays open");
            let answer: DaemonRequest =
                serde_json::from_slice(&answer_frame).expect("answer frame parses");
            assert_eq!(answer.id, "probe-e2e-1", "the answer echoes the probe id");
            assert_eq!(answer.action, JOB_CLASSIFY);
            assert_eq!(
                answer.payload["scope"], "workspace",
                "inside classifies inside"
            );

            let echo_input = json!({ "command": format!("echo {SENTINEL}") });
            let offer = JobOffer {
                job_id: "job-e2e-ship".to_owned(),
                session_id: "ses-TEST000001".to_owned(),
                seq: 0,
                tool: "execute_command".to_owned(),
                input: echo_input.clone(),
                cwd: None,
                workspace_root: workspace_for_fake.display().to_string(),
                timeout_seconds: 15,
                account: "usr-TEST000001".to_owned(),
                fingerprint: openbutler_daemon::auto_review::approvals::fingerprint(
                    "execute_command",
                    &echo_input,
                    &workspace_for_fake.display().to_string(),
                ),
            };
            let value = serde_json::to_value(&offer).expect("offer encodes");
            let mut frame = DaemonRequest::new(&offer.job_id, JOB_OFFER);
            frame.payload = value.as_object().expect("offer object").clone();
            let mut bytes = serde_json::to_vec(&frame).expect("frame encodes");
            bytes.push(b'\n');
            door.send_frame(&bytes).await;

            // Collect the whole wire answer: bounded output chunks with
            // a monotonic seq, then exactly one terminal result.
            let mut outputs: Vec<JobOutput> = Vec::new();
            let result: JobResult = loop {
                let frame = tokio::time::timeout(Duration::from_secs(15), door.recv_frame())
                    .await
                    .expect("the wire answers while the job runs")
                    .expect("the door stays open");
                let request: DaemonRequest =
                    serde_json::from_slice(&frame).expect("a frame parses");
                match request.action.as_str() {
                    JOB_OUTPUT => outputs.push(
                        serde_json::from_value(serde_json::Value::Object(request.payload))
                            .expect("an output frame"),
                    ),
                    JOB_RESULT => {
                        break serde_json::from_value(serde_json::Value::Object(request.payload))
                            .expect("a result frame");
                    }
                    other => panic!("unexpected frame from the serve: {other}"),
                }
            };
            // A drifted offer (fingerprint does not match the call it
            // carries) never spawns: failed terminal frame, no output.
            let drift_offer = JobOffer {
                job_id: "job-e2e-drift".to_owned(),
                session_id: "ses-TEST000001".to_owned(),
                seq: 0,
                tool: "execute_command".to_owned(),
                input: json!({ "command": "echo DRIFTED" }),
                cwd: None,
                workspace_root: workspace_for_fake.display().to_string(),
                timeout_seconds: 15,
                account: "usr-TEST000001".to_owned(),
                fingerprint: "0".repeat(64),
            };
            let drift_value = serde_json::to_value(&drift_offer).expect("offer encodes");
            let mut drift_frame = DaemonRequest::new(&drift_offer.job_id, JOB_OFFER);
            drift_frame.payload = drift_value.as_object().expect("offer object").clone();
            let mut drift_bytes = serde_json::to_vec(&drift_frame).expect("frame encodes");
            drift_bytes.push(b'\n');
            door.send_frame(&drift_bytes).await;
            // No output frame can precede it: the drifted offer never
            // spawns, so the very next frame is the terminal result.
            let drift_frame = tokio::time::timeout(Duration::from_secs(15), door.recv_frame())
                .await
                .expect("the drifted job answers while the serve runs")
                .expect("the door stays open");
            let drift_request: DaemonRequest =
                serde_json::from_slice(&drift_frame).expect("a frame parses");
            assert_eq!(
                drift_request.action, JOB_RESULT,
                "a drifted offer answers with its terminal frame only"
            );
            let drift_result: JobResult =
                serde_json::from_value(serde_json::Value::Object(drift_request.payload))
                    .expect("a result frame");
            assert_eq!(
                drift_result.state, "failed",
                "drift fails the job: {drift_result:?}"
            );
            assert!(
                drift_result
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .contains("drifted"),
                "the drift sentence travels: {drift_result:?}"
            );

            // A second offer, a non-shell tool: the shipped serve
            // dispatches it through its catalog and the tool's own
            // result value rides the terminal frame.
            let read_input = json!({ "path": "hello.txt" });
            let read_offer = JobOffer {
                job_id: "job-e2e-read".to_owned(),
                session_id: "ses-TEST000001".to_owned(),
                seq: 0,
                tool: "file_read".to_owned(),
                input: read_input.clone(),
                cwd: None,
                workspace_root: workspace_for_fake.display().to_string(),
                timeout_seconds: 15,
                account: "usr-TEST000001".to_owned(),
                fingerprint: openbutler_daemon::auto_review::approvals::fingerprint(
                    "file_read",
                    &read_input,
                    &workspace_for_fake.display().to_string(),
                ),
            };
            let read_value = serde_json::to_value(&read_offer).expect("offer encodes");
            let mut read_frame = DaemonRequest::new(&read_offer.job_id, JOB_OFFER);
            read_frame.payload = read_value.as_object().expect("offer object").clone();
            let mut read_bytes = serde_json::to_vec(&read_frame).expect("frame encodes");
            read_bytes.push(b'\n');
            door.send_frame(&read_bytes).await;
            let read_result: JobResult = loop {
                let frame = tokio::time::timeout(Duration::from_secs(15), door.recv_frame())
                    .await
                    .expect("the read job answers while the serve runs")
                    .expect("the door stays open");
                let request: DaemonRequest =
                    serde_json::from_slice(&frame).expect("a frame parses");
                match request.action.as_str() {
                    // Shell-shaped chunking is silent here; only the
                    // terminal frame carries this job's outcome.
                    JOB_OUTPUT => {}
                    JOB_RESULT => {
                        break serde_json::from_value(serde_json::Value::Object(request.payload))
                            .expect("a result frame");
                    }
                    other => panic!("unexpected frame from the serve: {other}"),
                }
            };
            assert_eq!(
                read_result.state, "finished",
                "the read finishes: {read_result:?}"
            );
            let read_body = read_result.result.expect("the result value travels home");
            assert_eq!(read_body["status"], "completed", "{read_body:?}");
            assert!(
                read_body["content"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("hello from origin"),
                "the file content travels in the result value: {read_body:?}"
            );

            // The door closes here: the serve's pump sees EOF and the
            // process exits cleanly.
            drop(door);

            let stdout: String = outputs
                .iter()
                .filter(|output| output.stream == "stdout")
                .map(|output| output.chunk.as_str())
                .collect();
            assert!(
                stdout.contains(SENTINEL),
                "the sentinel travels back: {stdout:?}"
            );
            let mut previous: Option<u64> = None;
            for output in &outputs {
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
            assert_eq!(result.state, "finished", "exit0 finishes: {result:?}");
            assert_eq!(result.exit_code, Some(0), "the process exit code");
        });
    });

    bound_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the fake binds the door");
    let mut serve = spawn_serve(&dir);
    // No Running-wait here: the fake's completed handshake IS the
    // proof the serve was up, and a poll for the pid file races the
    // exchange itself - on a fast host the whole run (handshake,
    // three jobs, door close) finishes and the serve exits cleanly
    // (removing its pid file) inside one poll interval. The join
    // below is the synchronization; the exit-status loop after it
    // proves the clean end.

    // The fake ran the whole exchange and closed the door: the shipped
    // serve stays up and redials; explicit shutdown ends it, and the
    // status reads the truth again.
    if let Err(error) = fake.join() {
        let log = std::fs::read_to_string(dir.join("serve-stderr.log")).unwrap_or_default();
        let alive_at_failure = serve.try_wait().ok().flatten();
        panic!(
            "the fake ran the exchange: {error:?}\nserve exit at failure: {alive_at_failure:?}\n--- serve stderr ---\n{log}"
        );
    }
    assert!(
        serve.try_wait().expect("poll the serve").is_none(),
        "the serve stays up after the door closes and redials"
    );
    executor::shutdown(&dir).expect("shutdown signals the serve");
    let deadline = Instant::now() + Duration::from_secs(10);
    let exit = loop {
        if let Some(exit) = serve.try_wait().expect("poll the serve") {
            break exit;
        }
        assert!(Instant::now() < deadline, "the serve exits after shutdown");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        !exit.success(),
        "a signalled serve does not exit zero: {exit:?}"
    );
    wait_for_status(&dir, false);

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&workspace);
}
