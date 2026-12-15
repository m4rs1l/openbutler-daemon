#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::grep::parse_grep_line;
use super::scope::resolve_abs;
use super::*;
use crate::settings::{PolicyTriple, SandboxMode};
use crate::tool_runtime::catalog::native_definition;
use openbutler_protocol::job::{JobOutput, JobResult};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn fake_handle() -> (OriginHandle, mpsc::UnboundedReceiver<Vec<u8>>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (
        OriginHandle {
            to_origin: tx,
            pending: Arc::new(Mutex::new(std::collections::HashMap::new())),
            outputs: Arc::new(Mutex::new(std::collections::HashMap::new())),
            shell: "posix".to_owned(),
            platform: "linux-x86_64".to_owned(),
            sandbox: "bwrap".to_owned(),
            hosted_servers: Vec::new(),
        },
        rx,
    )
}

/// Regression (security hunt): a flooding origin must not grow
/// the daemon's accumulated output without bound.
#[tokio::test]
async fn a_flooding_origin_cannot_grow_output_past_the_cap() {
    let (handle, mut to_origin_rx) = fake_handle();
    let backend = RemoteExecutorBackend::new(handle.clone());
    let pump_handle = handle.clone();
    let pump = tokio::spawn(async move {
        let bytes = to_origin_rx.recv().await.expect("run frame");
        let frame: DaemonRequest =
            serde_json::from_slice(bytes.strip_suffix(b"\n").unwrap_or(&bytes))
                .expect("run parses");
        assert_eq!(frame.action, JOB_RUN);
        let job_id = frame.payload["jobId"].as_str().expect("job id").to_owned();
        let sender = pump_handle
            .outputs
            .lock()
            .unwrap()
            .get(&job_id)
            .cloned()
            .expect("output lane registered");
        let chunk = "A".repeat(1024 * 1024);
        for seq in 0..80u64 {
            let _ = sender.send(JobOutput {
                job_id: job_id.clone(),
                seq,
                stream: "stdout".to_owned(),
                chunk: chunk.clone(),
            });
        }
        let waiter = pump_handle
            .pending
            .lock()
            .unwrap()
            .remove(&job_id)
            .expect("result waiter registered");
        let _ = waiter.send(JobResult {
            job_id,
            state: "finished".to_owned(),
            exit_code: Some(0),
            error: None,
            boundary: None,
        });
    });

    let dir = std::env::temp_dir().join(format!("ob-poc-remote-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let definition = native_definition("shell", &dir, None).expect("definition");
    let context = ToolCallContext::new(
        json!({ "command": "flood" }),
        PolicyTriple::WORKSPACE,
        dir.clone(),
        ExecutionHost::Client,
        dir.clone(),
        dir.clone(),
        "ses-AAAAAAAAA".to_owned(),
        None,
    )
    .expect("context");
    let result = backend.execute(&definition, context).await;
    pump.await.expect("pump finished");
    let _ = std::fs::remove_dir_all(&dir);
    let stdout_len = result["stdout"].as_str().expect("stdout").len();
    assert!(
        stdout_len <= crate::tool_runtime::tool_output::TOOL_OUTPUT_MAX_FILE_BYTES as usize,
        "accumulated stdout is capped: {stdout_len} bytes"
    );
}

#[test]
fn quoting_is_dialect_exact() {
    let posix = Dialect {
        shell: "posix".to_owned(),
        platform: "linux-x86_64".to_owned(),
    };
    assert_eq!(posix.q("a'b"), "'a'\\''b'");
    let ps = Dialect {
        shell: "powershell".to_owned(),
        platform: "windows-x86_64".to_owned(),
    };
    assert_eq!(ps.q("a'b"), "'a''b'");
}

#[test]
fn lexical_resolution_normalizes_dots() {
    assert_eq!(resolve_abs("/ws", "a/../b.txt"), "/ws/b.txt");
    assert_eq!(resolve_abs("/ws", "/etc/passwd"), "/etc/passwd");
    assert_eq!(resolve_abs("C:/ws", "x.txt"), "C:/ws/x.txt");
}

#[test]
fn cmd_dialect_generates_pure_cmd_commands() {
    let dialect = Dialect {
        shell: "cmd".to_owned(),
        platform: "windows-x86_64".to_owned(),
    };
    let probe = dialect.probe_cmd("C:/ws/file.txt");
    assert!(probe.contains("if exist"), "{probe}");
    assert!(probe.contains("%~zF"), "{probe}");
    assert!(!probe.contains("powershell"), "{probe}");
    let read = dialect.read_b64_cmd("C:/ws/file.txt");
    assert!(read.contains("certutil -encode"), "{read}");
    let trunc = dialect.trunc_cmd("C:/ws/f.ob-tmp", "C:/ws");
    assert!(trunc.contains("BEGIN CERTIFICATE"), "{trunc}");
    assert!(!trunc.to_lowercase().contains("powershell"), "{trunc}");
    let append = dialect.append_cmd("C:/ws/f.ob-tmp", "aGk=");
    assert!(append.starts_with("echo aGk= >>"), "{append}");
    let decode = dialect.decode_cmd("C:/ws/f.ob-tmp", "C:/ws/f.ob-dec");
    assert!(decode.contains("certutil -decode"), "{decode}");
    assert!(
        dialect
            .list_files_cmd("C:/ws")
            .starts_with("dir /s /b /a-d")
    );
    assert!(dialect.list_names_cmd("C:/ws").starts_with("dir /b /a"));
    let search = dialect.search_cmd("C:/ws", false, "needle", true);
    assert!(search.starts_with("findstr /s /n"), "{search}");
}

#[test]
fn grep_lines_parse_windows_drives() {
    let (path, line, text) = parse_grep_line(r"C:\ws\a.txt:12:hello: world").expect("parses");
    assert_eq!(path, r"C:\ws\a.txt");
    assert_eq!(line, 12);
    assert_eq!(text, "hello: world");
}

/// The sink temporal pin: the first chunk reaches the caller's
/// output sink while the job is still running — before the
/// origin is released to send its result. Streaming is proven by
/// ordering against the release signal, not by inspection.
#[tokio::test]
async fn shell_chunks_reach_the_sink_before_the_result() {
    use crate::tool_call::OutputSink;
    use std::time::Instant;

    #[derive(Debug, Default)]
    struct RecordingSink {
        seen: Arc<Mutex<Vec<(Instant, String)>>>,
    }
    impl OutputSink for RecordingSink {
        fn on_output(&self, text: &str) {
            self.seen
                .lock()
                .unwrap()
                .push((Instant::now(), text.to_owned()));
        }
    }

    let (handle, mut to_origin_rx) = fake_handle();
    let backend = RemoteExecutorBackend::new(handle.clone());
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let pump_handle = handle.clone();
    let pump = tokio::spawn(async move {
        let bytes = to_origin_rx.recv().await.expect("run frame");
        let frame: DaemonRequest =
            serde_json::from_slice(bytes.strip_suffix(b"\n").unwrap_or(&bytes))
                .expect("run parses");
        let job_id = frame.payload["jobId"].as_str().expect("job id").to_owned();
        let sender = pump_handle
            .outputs
            .lock()
            .unwrap()
            .get(&job_id)
            .cloned()
            .expect("output lane registered");
        let _ = sender.send(JobOutput {
            job_id: job_id.clone(),
            seq: 0,
            stream: "stdout".to_owned(),
            chunk: "first-line\n".to_owned(),
        });
        let _ = release_rx.await;
        let _ = sender.send(JobOutput {
            job_id: job_id.clone(),
            seq: 1,
            stream: "stdout".to_owned(),
            chunk: "second-line\n".to_owned(),
        });
        let waiter = pump_handle
            .pending
            .lock()
            .unwrap()
            .remove(&job_id)
            .expect("result waiter registered");
        let _ = waiter.send(JobResult {
            job_id,
            state: "finished".to_owned(),
            exit_code: Some(0),
            error: None,
            boundary: None,
        });
    });

    let dir = std::env::temp_dir().join(format!("ob-remote-sink-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let definition = native_definition("shell", &dir, None).expect("definition");
    let sink = Arc::new(RecordingSink::default());
    let context = ToolCallContext::new(
        json!({ "command": "flood" }),
        PolicyTriple::WORKSPACE,
        dir.clone(),
        ExecutionHost::Client,
        dir.clone(),
        dir.clone(),
        "ses-AAAAAAAAA".to_owned(),
        None,
    )
    .expect("context")
    .with_output_sink(Some(sink.clone() as Arc<dyn OutputSink>));
    let exec = tokio::spawn(async move { backend.execute(&definition, context).await });

    // Until the pump is released, only the first chunk may arrive:
    // observing it here proves forwarding happens during the run,
    // not buffered to the end.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let arrived = {
            let seen = sink.seen.lock().unwrap();
            seen.iter().any(|(_, text)| text.contains("first-line"))
        };
        if arrived {
            break;
        }
        assert!(Instant::now() < deadline, "first chunk never streamed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    {
        let seen = sink.seen.lock().unwrap();
        assert!(
            seen.iter().all(|(_, text)| !text.contains("second-line")),
            "the second chunk must not arrive before release: {seen:?}"
        );
    }
    let _ = release_tx.send(());
    let result = exec.await.expect("execute task");
    pump.await.expect("pump finished");
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        result["stdout"]
            .as_str()
            .unwrap_or("")
            .contains("first-line")
    );
    assert!(
        result["stdout"]
            .as_str()
            .unwrap_or("")
            .contains("second-line")
    );
    let seen = sink.seen.lock().unwrap();
    let first_at = seen
        .iter()
        .find(|(_, text)| text.contains("first-line"))
        .expect("first chunk recorded")
        .0;
    let second_at = seen
        .iter()
        .find(|(_, text)| text.contains("second-line"))
        .expect("second chunk recorded")
        .0;
    assert!(first_at < second_at, "chunks stay in arrival order");
}

/// The effective sandbox axis maps to the per-job wrap instruction
/// the wire carries, word for word (`wrap` / `plain` / `read-only`).
#[test]
fn the_job_sandbox_literal_follows_the_effective_axis() {
    assert_eq!(
        job_sandbox_for(SandboxMode::WorkspaceWrite),
        JobSandbox::Wrap
    );
    assert_eq!(
        job_sandbox_for(SandboxMode::DangerFullAccess),
        JobSandbox::Plain
    );
    assert_eq!(job_sandbox_for(SandboxMode::ReadOnly), JobSandbox::ReadOnly);
    let word = |mode: SandboxMode| {
        serde_json::to_value(job_sandbox_for(mode))
            .expect("encodes")
            .as_str()
            .expect("word")
            .to_owned()
    };
    assert_eq!(word(SandboxMode::WorkspaceWrite), "wrap");
    assert_eq!(word(SandboxMode::DangerFullAccess), "plain");
    assert_eq!(word(SandboxMode::ReadOnly), "read-only");
}
