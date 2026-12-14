#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::grep::parse_grep_line;
use super::scope::resolve_abs;
use super::*;
use crate::settings::ApprovalMode;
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
    let definition = native_definition("execute_command", &dir, None).expect("definition");
    let context = ToolCallContext::new(
        json!({ "command": "flood" }),
        ApprovalMode::Workspace,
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
