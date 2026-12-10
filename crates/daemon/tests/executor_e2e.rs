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
use openbutler_protocol::job::{JOB_OFFER, JOB_OUTPUT, JOB_RESULT, JobOffer, JobOutput, JobResult};
use serde_json::json;

const TOKEN: &str = "synthetic-session-token";
const SENTINEL: &str = "ship-e2e-42";

/// The lifecycle harness: the real binary in its serve mode.
fn spawn_serve(dir: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_openbutlerd"))
        .arg("executor")
        .env("OPENBUTLER_DATA_DIR", dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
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
            "status never reached running={want_running}"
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

            let offer = JobOffer {
                job_id: "job-e2e-ship".to_owned(),
                session_id: "ses-TEST000001".to_owned(),
                seq: 0,
                tool: "execute_command".to_owned(),
                input: json!({ "command": format!("echo {SENTINEL}") }),
                cwd: None,
                workspace_root: workspace_for_fake.display().to_string(),
                timeout_seconds: 15,
                account: "usr-TEST000001".to_owned(),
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
    let status = wait_for_status(&dir, true);
    let LifecycleStatus::Running(pid) = status else {
        panic!("the serve reports running");
    };
    assert_eq!(
        u64::from(serve.id()),
        pid,
        "the pid inside the status is the serve's own"
    );

    // The fake ran the whole exchange and closed the door: the shipped
    // serve exits cleanly and the status reads the truth again.
    fake.join().expect("the fake ran the exchange");
    let deadline = Instant::now() + Duration::from_secs(10);
    let exit = loop {
        if let Some(exit) = serve.try_wait().expect("poll the serve") {
            break exit;
        }
        assert!(
            Instant::now() < deadline,
            "the serve exits after the door closes"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(exit.success(), "a clean end exits zero: {exit:?}");
    wait_for_status(&dir, false);

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&workspace);
}
