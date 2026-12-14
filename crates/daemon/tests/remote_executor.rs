#![allow(clippy::unwrap_used, clippy::expect_used)]
//! The vertical slice: a remote-routed call classifies through its
//! origin, assesses with that answer, offers the job, streams output
//! and completes (spec: remote client executor, faz8a task 5).

mod common;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use common::temp_data_dir;
use openbutler_daemon::dispatch::Host;
use openbutler_daemon::executor::{
    MISSING_ORIGIN_SENTENCE, OriginBinding, OriginHandle, OriginRegistry,
};
use openbutler_daemon::ledger::LedgerWriter;
use openbutler_daemon::server;
use openbutler_daemon::settings::ApprovalMode;
use openbutler_daemon::tool_runtime::execution::{ExecutionHost, ToolBackend};
use openbutler_daemon::tool_runtime::pipeline::{
    ApprovalOutcome, GateDecision, ToolCallContext, ToolDefinition, assess_routed, run_tool_call,
};
use openbutler_daemon::tool_runtime::workspace_scope::WorkspaceScope;

use openbutler_protocol::envelope::DaemonRequest;
use openbutler_protocol::job::{JOB_OUTPUT, JOB_RESULT, JOB_RUN, JobResult};
use serde_json::json;
use tokio::sync::mpsc;

// --- fixtures ---------------------------------------------------------------

/// A definition whose scope hook panics: the classified answer must
/// reach the gate instead of the local hook (the fold under test).
fn unreachable_scope(_context: &ToolCallContext) -> WorkspaceScope {
    panic!("the local scope hook must not run for a remote call");
}

fn echo_tool() -> ToolDefinition {
    ToolDefinition {
        provider_id: "host".into(),
        name: "execute_command".into(),
        description: "echo stand-in".to_owned(),
        parameters: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        effect_json: r#"{"change":"unknown","data":"unknown","network":"possible","reversible":"unknown","outbound":"model"}"#,
        max_result_chars: 16_000,
        scope: unreachable_scope,
        execute: |context| {
            let command = context.input["command"]
                .as_str()
                .unwrap_or("echo")
                .to_owned();
            Box::pin(async move {
                json!({ "status": "completed", "exitCode": 0, "stdout": format!("{command}\n"), "stderr": "" })
            })
        },
    }
}

fn context(dir: &Path, origin: &str, registry: Arc<OriginRegistry>) -> ToolCallContext {
    // The workspace sits beside the data dir, never inside it: the
    // state set owns everything under the data dir.
    let workspace = std::path::PathBuf::from(format!("{}-workspace", dir.display()));
    ToolCallContext::new(
        json!({ "command": "echo remote" }),
        ApprovalMode::Workspace,
        workspace,
        ExecutionHost::Client,
        dir.join("scratch"),
        dir.to_path_buf(),
        "ses-AAAAAAAAA".to_owned(),
        None,
    )
    .expect("plain input carries no timeout field")
    .with_account("remote-test-account")
    .with_origin(origin)
    .with_origin_registry(registry)
}

fn test_binding() -> OriginBinding {
    OriginBinding {
        account_id: "remote-test-account".to_owned(),
        session_id: "ses-remote-test".to_owned(),
    }
}

/// A handle plus its receive lane; the maps are shared with the fake.
fn remote_handle() -> (OriginHandle, mpsc::UnboundedReceiver<Vec<u8>>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let handle = OriginHandle {
        to_origin: tx,
        pending: Arc::new(Mutex::new(HashMap::new())),
        outputs: Arc::new(Mutex::new(HashMap::new())),
        shell: "posix".to_owned(),
        platform: "linux-x86_64".to_owned(),
        sandbox: "bwrap".to_owned(),
        hosted_servers: Vec::new(),
    };
    (handle, rx)
}

fn parse_frame(frame: Vec<u8>) -> DaemonRequest {
    let text = String::from_utf8(frame).expect("utf8 frame");
    serde_json::from_str(text.trim()).expect("frame is a request")
}

// --- the slice --------------------------------------------------------------

#[tokio::test]
async fn a_remote_job_classifies_offers_and_completes() {
    let origin = "machine-happy-1";
    let dir = temp_data_dir("remote-happy");
    let (handle, mut rx) = remote_handle();
    let fake_handle = handle.clone();
    let registry = Arc::new(OriginRegistry::default());
    registry.subscribe(origin, handle, test_binding());

    let fake = tokio::spawn(async move {
        // The gate is daemon-side lexical now: no probe travels.
        // Exactly one run, then one output chunk and the result.
        let offer = parse_frame(rx.recv().await.expect("run"));
        assert_eq!(offer.action, JOB_RUN, "one run follows the gate");
        assert_eq!(offer.payload["command"], "echo remote");
        let job_id = offer.payload["jobId"].as_str().expect("jobId").to_owned();
        assert!(rx.try_recv().is_err(), "exactly one run");

        let outputs = fake_handle.outputs.lock().unwrap();
        let output = outputs.get(&job_id).expect("output lane registered");
        output
            .send(openbutler_protocol::job::JobOutput {
                job_id: job_id.clone(),
                seq: 1,
                stream: "stdout".to_owned(),
                chunk: "from the origin\n".to_owned(),
            })
            .expect("the lane lives");
        drop(outputs);

        let mut pending = fake_handle.pending.lock().unwrap();
        let result = pending.remove(&job_id).expect("result lane registered");
        result
            .send(JobResult {
                job_id,
                state: "finished".to_owned(),
                exit_code: Some(0),
                error: None,
                boundary: Some("bwrap".to_owned()),
            })
            .expect("the waiter lives");
    });

    let ctx = context(&dir, origin, registry.clone());
    let decision = assess_routed(&echo_tool(), &ctx, "machine-daemon-x")
        .await
        .expect("a subscribed origin gates");
    assert!(
        matches!(decision, GateDecision::AutoApproved),
        "the workspace classifies inside lexically: {decision:?}"
    );

    let mut ledger = LedgerWriter::open(&dir).expect("writer opens");
    let outcome = run_tool_call(
        &echo_tool(),
        &ctx,
        "req-remote-1",
        None,
        ApprovalOutcome::Approved,
        &mut ledger,
    )
    .await;
    assert_eq!(outcome.result["status"], "completed", "{outcome:?}");
    assert_eq!(
        outcome.result["stdout"], "from the origin\n",
        "the streamed output lands in the result"
    );
    fake.await.expect("the fake ran");

    registry.drop_origin(origin);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An origin that declared no sandbox boundary is unbounded:
/// its in-workspace shell call goes to manual approval exactly
/// like a local host without a native layer.
#[tokio::test]
async fn an_unbounded_origin_shell_call_needs_approval() {
    let origin = "machine-unbounded-1";
    let dir = temp_data_dir("remote-unbounded");
    let (mut handle, _rx) = remote_handle();
    handle.sandbox = "none".to_owned();
    let registry = Arc::new(OriginRegistry::default());
    registry.subscribe(origin, handle, test_binding());

    let ctx = context(&dir, origin, registry.clone());
    let decision = assess_routed(&echo_tool(), &ctx, "machine-daemon-x")
        .await
        .expect("a subscribed origin gates");
    assert!(
        matches!(&decision, GateDecision::NeedsApproval { gate_reason } if *gate_reason == openbutler_daemon::tool_runtime::pipeline::GateReason::ManualReview),
        "unbounded origin shell needs approval: {decision:?}"
    );

    registry.drop_origin(origin);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A file_read decomposes into origin commands: a probe, then the
/// base64 read; the daemon shapes the local reader's result from
/// the fetched bytes.
#[tokio::test]
async fn a_file_read_decomposes_into_probe_and_read_commands() {
    use base64::Engine;
    let origin = "machine-read-1";
    let dir = temp_data_dir("remote-read");
    let (handle, mut rx) = remote_handle();
    let fake_handle = handle.clone();

    let fake = tokio::spawn(async move {
        // First run: the probe. Answer `file 5`.
        let probe = parse_frame(rx.recv().await.expect("probe run"));
        assert_eq!(probe.action, JOB_RUN);
        let probe_cmd = probe.payload["command"].as_str().expect("command");
        assert!(
            probe_cmd.contains("hello.txt"),
            "probe targets the file: {probe_cmd}"
        );
        let probe_id = probe.payload["jobId"].as_str().expect("jobId").to_owned();
        let sender = fake_handle
            .outputs
            .lock()
            .unwrap()
            .get(&probe_id)
            .cloned()
            .expect("lane");
        sender
            .send(openbutler_protocol::job::JobOutput {
                job_id: probe_id.clone(),
                seq: 1,
                stream: "stdout".to_owned(),
                chunk: "file 5\n".to_owned(),
            })
            .expect("lane lives");
        drop(sender);
        fake_handle
            .pending
            .lock()
            .unwrap()
            .remove(&probe_id)
            .expect("waiter")
            .send(JobResult {
                job_id: probe_id,
                state: "finished".to_owned(),
                exit_code: Some(0),
                error: None,
                boundary: Some("bwrap".to_owned()),
            })
            .expect("waiter lives");

        // Second run: the read, answered with base64 of `hello`.
        let read = parse_frame(rx.recv().await.expect("read run"));
        assert_eq!(read.action, JOB_RUN);
        let read_id = read.payload["jobId"].as_str().expect("jobId").to_owned();
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"hello");
        let sender = fake_handle
            .outputs
            .lock()
            .unwrap()
            .get(&read_id)
            .cloned()
            .expect("lane");
        sender
            .send(openbutler_protocol::job::JobOutput {
                job_id: read_id.clone(),
                seq: 1,
                stream: "stdout".to_owned(),
                chunk: b64,
            })
            .expect("lane lives");
        drop(sender);
        fake_handle
            .pending
            .lock()
            .unwrap()
            .remove(&read_id)
            .expect("waiter")
            .send(JobResult {
                job_id: read_id,
                state: "finished".to_owned(),
                exit_code: Some(0),
                error: None,
                boundary: Some("bwrap".to_owned()),
            })
            .expect("waiter lives");
    });

    let backend = openbutler_daemon::tool_runtime::execution::RemoteExecutorBackend::new(handle);
    let definition = openbutler_daemon::tool_runtime::catalog::native_definition(
        "file_read",
        &dir.join("workspace"),
        None,
    )
    .expect("definition");
    let registry = Arc::new(OriginRegistry::default());
    let mut ctx = context(&dir, origin, registry.clone());
    ctx.input = json!({ "path": "hello.txt" });
    let outcome = backend.execute(&definition, ctx).await;
    assert_eq!(outcome["status"], "completed", "{outcome}");
    assert_eq!(outcome["content"], "hello", "{outcome}");
    assert_eq!(outcome["sizeBytes"], 5, "{outcome}");

    fake.await.expect("the fake ran");
    registry.drop_origin(origin);
    let _ = std::fs::remove_dir_all(&dir);
}
#[tokio::test]
async fn a_state_target_refuses_before_any_run() {
    let origin = "machine-state-1";
    let dir = temp_data_dir("remote-state");
    let (handle, _rx) = remote_handle();
    let registry = Arc::new(OriginRegistry::default());
    registry.subscribe(origin, handle, test_binding());

    // The call's cwd is the daemon data dir itself: lexical scope
    // answers State and the gate refuses with the pinned sentence.
    let mut ctx = context(&dir, origin, registry.clone());
    ctx.input = json!({ "command": "echo x", "cwd": dir.display().to_string() });
    let decision = assess_routed(&echo_tool(), &ctx, "machine-daemon-x")
        .await
        .expect("a subscribed origin gates");
    assert!(
        matches!(&decision, GateDecision::Refused { message } if message.as_str() == openbutler_daemon::self_protected::REFUSAL),
        "state refuses with the pinned sentence: {decision:?}"
    );

    registry.drop_origin(origin);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_offline_origin_fails_with_the_pinned_sentence() {
    let origin = "machine-never-1";
    let dir = temp_data_dir("remote-gone");
    let registry = Arc::new(OriginRegistry::default());
    let ctx = context(&dir, origin, registry.clone());
    let error = assess_routed(&echo_tool(), &ctx, "machine-daemon-x")
        .await
        .expect_err("an unsubscribed origin fails the job");
    assert_eq!(
        error.to_string(),
        MISSING_ORIGIN_SENTENCE,
        "the cause renders the pinned sentence"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
// --- over the wire (the pump routes) ---------------------------------------

#[cfg(windows)]
mod client {
    pub type Stream = tokio::net::windows::named_pipe::NamedPipeClient;

    pub async fn connect(endpoint: &openbutler_daemon::server::socket::ResolvedEndpoint) -> Stream {
        loop {
            match tokio::net::windows::named_pipe::ClientOptions::new().open(endpoint.socket_name())
            {
                Ok(client) => return client,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            }
        }
    }
}

#[cfg(unix)]
mod client {
    pub type Stream = tokio::net::UnixStream;

    pub async fn connect(endpoint: &openbutler_daemon::server::socket::ResolvedEndpoint) -> Stream {
        loop {
            match Stream::connect(endpoint.socket_name()).await {
                Ok(stream) => return stream,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            }
        }
    }
}

/// Writes one newline frame and returns the next complete line.
async fn exchange(client: &mut client::Stream, frame: &str) -> String {
    use tokio::io::AsyncWriteExt;
    let mut payload = frame.as_bytes().to_vec();
    payload.push(b'\n');
    client.write_all(&payload).await.unwrap();
    read_line(client).await
}

async fn read_line(client: &mut client::Stream) -> String {
    use tokio::io::AsyncReadExt;
    let mut buffer = Vec::new();
    loop {
        let mut chunk = [0u8; 4096];
        let read = client.read(&mut chunk).await.unwrap();
        assert!(read > 0, "connection closed before a line arrived");
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
            return String::from_utf8(buffer[..newline].to_vec()).unwrap();
        }
    }
}

/// Serves one pipe connection for the wire tests and returns it.
async fn serve_one(
    data_dir: &Path,
) -> (
    Arc<Host>,
    tokio::task::JoinHandle<std::io::Result<()>>,
    client::Stream,
) {
    let endpoint = server::socket::endpoint_for(data_dir);
    let host = Arc::new(Host::new());
    let shutdown = host.subscribe_shutdown();
    let served = tokio::spawn(server::socket::serve(
        endpoint.clone(),
        host.clone(),
        shutdown,
    ));
    let stream = client::connect(&endpoint).await;
    (host, served, stream)
}

async fn stop(host: &Arc<Host>, served: tokio::task::JoinHandle<std::io::Result<()>>) {
    host.request_shutdown();
    served.await.expect("server must stop").expect("clean stop");
}

#[tokio::test]
async fn an_oversized_inbound_frame_closes_the_executor_connection() {
    let data_dir = temp_data_dir("remote-oversized");
    let (host, served, mut stream) = serve_one(&data_dir).await;

    // Subscribe first: the slot exists, so its loss is observable.
    let origin = "machine-oversized-1";
    let ack = exchange(
        &mut stream,
        &format!(
            r#"{{"version":2,"id":"sub1","action":"executor.subscribe","originId":"{origin}"}}"#
        ),
    )
    .await;
    assert!(ack.contains("subscribed"), "the subscribe acks: {ack}");
    assert!(
        host.origin_registry().get(origin).is_some(),
        "the pump registered the origin"
    );

    // One frame over the cap: the decoder refuses and the pump exits,
    // dropping the slot (the existing frame-cap behaviour).
    use tokio::io::AsyncWriteExt;
    let mut oversized = Vec::with_capacity(33 * 1024 * 1024);
    oversized.extend_from_slice(br#"{"version":2,"id":"big","action":"job.output","pad":""#);
    oversized.extend(std::iter::repeat_n(b'x', 33 * 1024 * 1024));
    oversized.extend_from_slice(b"\"}\n");
    // The server refuses at the cap and closes while the rest of the
    // frame is still in flight - a broken pipe here is the expected
    // half of the behaviour, not a test failure.
    let _ = stream.write_all(&oversized).await;

    // The peer observes the close; the slot is gone.
    use tokio::io::AsyncReadExt;
    let mut probe = [0u8; 8];
    let read = stream.read(&mut probe).await.unwrap_or(0);
    assert_eq!(read, 0, "the breached frame closes the connection");
    assert!(
        host.origin_registry().get(origin).is_none(),
        "the pump dropped the slot on its way out"
    );

    stop(&host, served).await;
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn the_pump_routes_a_full_job_over_the_wire() {
    let data_dir = temp_data_dir("remote-pump");
    let (host, served, mut stream) = serve_one(&data_dir).await;
    use openbutler_protocol::job::EXECUTOR_PROTOCOL_VERSION;

    // Hello first: the v3 bridge range negotiates to 3.
    let hello_ack = exchange(
        &mut stream,
        r#"{"version":3,"id":"hello1","action":"executor.hello","protocolMin":3,"protocolMax":3,"executorVersion":"0.1.0","capabilities":["cancel"],"shell":"powershell","sandbox":"mxc"}"#,
    )
    .await;
    let hello_value: serde_json::Value = serde_json::from_str(&hello_ack).expect("hello ack");
    assert_eq!(hello_value["result"]["chosenVersion"], 3, "{hello_ack}");

    let origin = "machine-pump-1";
    let ack = exchange(
        &mut stream,
        &format!(
            r#"{{"version":3,"id":"sub1","action":"executor.subscribe","originId":"{origin}"}}"#
        ),
    )
    .await;
    assert!(ack.contains("subscribed"), "the subscribe acks: {ack}");

    // The daemon side: the backend over the registered pump handle.
    // The wire subscribe rode the machine pipe (empty account), so
    // its records carry the empty owner the binding allows.
    let handle = host
        .origin_registry()
        .get(origin)
        .expect("the pump registered");
    assert_eq!(
        handle.shell, "powershell",
        "the hello shell rides the handle"
    );
    assert_eq!(
        handle.sandbox, "mxc",
        "the declared boundary rides the handle"
    );
    let dir = temp_data_dir("remote-pump-caller");
    let ctx = context(&dir, origin, host.origin_registry().clone()).with_account("");

    // The origin side, over the socket: one run, then output + result.
    let origin_side = tokio::spawn(async move {
        let run_line = read_line(&mut stream).await;
        let run: DaemonRequest = serde_json::from_str(&run_line).expect("run frame");
        assert_eq!(run.action, JOB_RUN, "one run follows the gate");
        assert_eq!(run.version, EXECUTOR_PROTOCOL_VERSION);
        let job_id = run.payload["jobId"].as_str().expect("jobId").to_owned();

        let output = serde_json::to_string(&DaemonRequest {
            version: EXECUTOR_PROTOCOL_VERSION,
            id: format!("out-{job_id}"),
            action: JOB_OUTPUT.to_owned(),
            payload: json!({
                "jobId": job_id,
                "seq": 1,
                "stream": "stdout",
                "chunk": "over the wire\n",
            })
            .as_object()
            .expect("object")
            .clone(),
        })
        .expect("output frame");
        let mut payload = output.into_bytes();
        payload.push(b'\n');
        use tokio::io::AsyncWriteExt;
        stream.write_all(&payload).await.unwrap();

        let result = serde_json::to_string(&DaemonRequest {
            version: EXECUTOR_PROTOCOL_VERSION,
            id: format!("res-{job_id}"),
            action: JOB_RESULT.to_owned(),
            payload: json!({
                "jobId": job_id,
                "state": "finished",
                "exitCode": 0,
                "boundary": "mxc",
            })
            .as_object()
            .expect("object")
            .clone(),
        })
        .expect("result frame");
        let mut payload = result.into_bytes();
        payload.push(b'\n');
        stream.write_all(&payload).await.unwrap();
        stream
    });

    let decision = assess_routed(&echo_tool(), &ctx, "machine-daemon-x")
        .await
        .expect("the subscribed origin gates lexically");
    assert!(
        matches!(decision, GateDecision::AutoApproved),
        "in-workspace classifies inside: {decision:?}"
    );

    let backend = openbutler_daemon::tool_runtime::execution::RemoteExecutorBackend::new(handle);
    let outcome = backend
        .execute(
            &echo_tool(),
            context(&dir, origin, host.origin_registry().clone()).with_account(""),
        )
        .await;
    assert_eq!(outcome["status"], "completed", "{outcome}");
    assert_eq!(outcome["stdout"], "over the wire\n", "{outcome}");

    origin_side.await.expect("the origin side ran");
    stop(&host, served).await;
    host.origin_registry().drop_origin(origin);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&dir);
}
/// The claim binds to the admitting account: a second account cannot
/// steal a live origin, and revoking the owning member kills its pump
/// at the next job frame (the lease re-verification), unregistering
/// the origin instead of leaving a revoked executor receiving jobs.
#[tokio::test]
async fn a_revoked_accounts_pump_dies_and_its_origin_cannot_be_stolen() {
    use openbutler_daemon::auth::UserStore;
    use tokio::io::AsyncWriteExt;

    let data_dir = temp_data_dir("remote-reval");
    let store = UserStore::new(&data_dir);
    store.create("owner", "correct horse battery").unwrap();
    store.add("guest", "member password 1", "member").unwrap();
    let member_id = store
        .verify("guest", "member password 1")
        .unwrap()
        .expect("member id");

    let (host, served, mut stream) = serve_one(&data_dir).await;
    let origin = "machine-reval-1";

    // The member logs in over the pipe and subscribes its origin.
    let login = exchange(
        &mut stream,
        r#"{"version":2,"id":"login-member","action":"login","username":"guest","password":"member password 1","device":"poc-reval"}"#,
    )
    .await;
    assert!(login.contains("token"), "member login: {login}");
    let ack = exchange(
        &mut stream,
        &format!(
            r#"{{"version":2,"id":"sub1","action":"executor.subscribe","originId":"{origin}"}}"#
        ),
    )
    .await;
    assert!(ack.contains("subscribed"), "the subscribe acks: {ack}");
    assert_eq!(
        host.origin_registry().binding(origin).map(|b| b.account_id),
        Some(member_id.clone()),
        "the claim binds to the admitting account"
    );

    // A different account cannot steal the claimed origin.
    let endpoint = server::socket::endpoint_for(&data_dir);
    let mut other = client::connect(&endpoint).await;
    let login2 = exchange(
        &mut other,
        r#"{"version":2,"id":"login-admin","action":"login","username":"owner","password":"correct horse battery","device":"poc-reval-2"}"#,
    )
    .await;
    assert!(login2.contains("token"), "admin login: {login2}");
    let refused = exchange(
        &mut other,
        &format!(
            r#"{{"version":2,"id":"sub2","action":"executor.subscribe","originId":"{origin}"}}"#
        ),
    )
    .await;
    assert!(
        refused.contains("already claimed"),
        "cross-account claim refuses: {refused}"
    );
    assert_eq!(
        host.origin_registry().binding(origin).map(|b| b.account_id),
        Some(member_id.clone()),
        "the original claim survives the steal attempt"
    );

    // Revoke the member: disable deletes its device sessions, so the
    // pump's re-verification fails at the next job frame and the pump
    // unregisters instead of answering classify probes for it.
    store.disable("guest").expect("disable member");
    let mut payload =
        br#"{"version":2,"id":"probe-1","action":"job.classify","payload":{"scope":"workspace"}}"#
            .to_vec();
    payload.push(b'\n');
    stream.write_all(&payload).await.unwrap();
    for _ in 0..100 {
        if host.origin_registry().get(origin).is_none() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        host.origin_registry().get(origin).is_none(),
        "the revoked pump unregistered"
    );
    assert!(
        host.origin_registry().binding(origin).is_none(),
        "the binding released with the pump"
    );

    stop(&host, served).await;
    host.origin_registry().drop_origin(origin);
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// Enrollment credential end to end over the pipe: the first claim
/// mints it into the ack, a later claim from the same account
/// without it is refused (the live pump untouched), and presenting
/// it subscribes again.
#[tokio::test]
async fn an_origin_claim_requires_the_enrolled_credential() {
    use openbutler_daemon::auth::UserStore;

    let data_dir = temp_data_dir("remote-cred");
    let store = UserStore::new(&data_dir);
    store.create("owner", "correct horse battery").unwrap();
    store.add("guest", "member password 1", "member").unwrap();
    let member_id = store
        .verify("guest", "member password 1")
        .unwrap()
        .expect("member id");

    let (host, served, mut stream) = serve_one(&data_dir).await;
    let origin = "machine-cred-1";
    let endpoint = server::socket::endpoint_for(&data_dir);

    let login = |device: &str| {
        format!(
            r#"{{"version":2,"id":"login-{device}","action":"login","username":"guest","password":"member password 1","device":"{device}"}}"#
        )
    };
    let subscribe = |credential: Option<&str>| {
        let cred = credential
            .map(|c| format!(r#","originCredential":"{c}""#))
            .unwrap_or_default();
        format!(
            r#"{{"version":2,"id":"sub-cred","action":"executor.subscribe","originId":"{origin}"{cred}}}"#
        )
    };

    // First claim enrolls: the ack carries the minted credential once.
    let login1 = exchange(&mut stream, &login("poc-cred-1")).await;
    assert!(login1.contains("token"), "member login: {login1}");
    let ack = exchange(&mut stream, &subscribe(None)).await;
    assert!(ack.contains("subscribed"), "first claim acks: {ack}");
    let ack_value: serde_json::Value = serde_json::from_str(&ack).expect("ack parses");
    let credential = ack_value["result"]["originCredential"]
        .as_str()
        .expect("the minted credential travels in the ack")
        .to_owned();
    assert_eq!(
        host.origin_registry().binding(origin).map(|b| b.account_id),
        Some(member_id.clone())
    );

    // Same account, new connection, no credential: refused, and the
    // live claim (first pump) is untouched.
    let mut second = client::connect(&endpoint).await;
    let login2 = exchange(&mut second, &login("poc-cred-2")).await;
    assert!(login2.contains("token"), "member login 2: {login2}");
    let refused = exchange(&mut second, &subscribe(None)).await;
    assert!(
        refused.contains("credential was refused"),
        "a credential-less re-claim refuses: {refused}"
    );
    assert_eq!(
        host.origin_registry().binding(origin).map(|b| b.account_id),
        Some(member_id.clone()),
        "the enrolled claim survives"
    );

    // Presenting the enrolled credential subscribes again.
    let mut third = client::connect(&endpoint).await;
    let login3 = exchange(&mut third, &login("poc-cred-3")).await;
    assert!(login3.contains("token"), "member login 3: {login3}");
    let ack3 = exchange(&mut third, &subscribe(Some(&credential))).await;
    assert!(ack3.contains("subscribed"), "credential claim acks: {ack3}");

    stop(&host, served).await;
    host.origin_registry().drop_origin(origin);
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn hello_disjoint_ranges_refuse_with_the_update_sentence() {
    let data_dir = temp_data_dir("remote-hello-disjoint");
    let (host, served, mut stream) = serve_one(&data_dir).await;

    let refused = exchange(
        &mut stream,
        r#"{"version":99,"id":"hello1","action":"executor.hello","protocolMin":5,"protocolMax":6,"executorVersion":"9.9.9","capabilities":[]}"#,
    )
    .await;
    assert!(
        refused.contains("No common executor protocol version"),
        "disjoint hello refuses with the update sentence: {refused}"
    );
    assert!(
        refused.contains("Update the daemon"),
        "an executor ahead of the daemon is sent to update the daemon: {refused}"
    );

    use tokio::io::AsyncReadExt;
    let mut probe = [0u8; 8];
    let read = stream.read(&mut probe).await.unwrap_or(0);
    assert_eq!(read, 0, "the refused hello closes the connection");

    stop(&host, served).await;
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn hello_below_range_refuses_toward_updating_the_executor() {
    let data_dir = temp_data_dir("remote-hello-below");
    let (host, served, mut stream) = serve_one(&data_dir).await;

    let refused = exchange(
        &mut stream,
        r#"{"version":0,"id":"hello1","action":"executor.hello","protocolMin":0,"protocolMax":1,"executorVersion":"0.0.1","capabilities":[]}"#,
    )
    .await;
    assert!(
        refused.contains("openbutler executor update"),
        "an executor behind the daemon is sent to update itself: {refused}"
    );

    stop(&host, served).await;
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn hello_overlap_then_subscribe_at_the_chosen_version() {
    let data_dir = temp_data_dir("remote-hello-overlap");
    let (host, served, mut stream) = serve_one(&data_dir).await;

    let ack = exchange(
        &mut stream,
        r#"{"version":2,"id":"hello1","action":"executor.hello","protocolMin":1,"protocolMax":3,"executorVersion":"0.2.0","capabilities":["classify"]}"#,
    )
    .await;
    let ack_value: serde_json::Value = serde_json::from_str(&ack).expect("hello ack parses");
    assert_eq!(
        ack_value["result"]["chosenVersion"], 3,
        "the highest common version is chosen: {ack}"
    );

    let origin = "machine-hello-1";
    let sub_ack = exchange(
        &mut stream,
        &format!(
            r#"{{"version":3,"id":"sub1","action":"executor.subscribe","originId":"{origin}"}}"#
        ),
    )
    .await;
    assert!(
        sub_ack.contains("subscribed"),
        "subscribe after hello acks: {sub_ack}"
    );
    assert!(
        host.origin_registry().get(origin).is_some(),
        "the pump registered"
    );

    stop(&host, served).await;
    host.origin_registry().drop_origin(origin);
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn remote_scope_reads_the_command_text_like_the_local_hook() {
    use openbutler_daemon::tool_runtime::execution::remote::remote_scope;
    let dir = temp_data_dir("remote-scope-parity");
    let scope_of = |input: serde_json::Value| {
        let workspace = std::path::PathBuf::from(format!("{}-workspace", dir.display()));
        let ctx = ToolCallContext::new(
            input,
            ApprovalMode::Workspace,
            workspace,
            ExecutionHost::Client,
            dir.join("scratch"),
            dir.clone(),
            "ses-AAAAAAAAA".to_owned(),
            None,
        )
        .expect("plain input carries no timeout field");
        remote_scope("execute_command", &ctx)
    };
    assert_eq!(
        scope_of(json!({ "command": "echo hi" })),
        WorkspaceScope::Workspace,
        "a bare in-workspace command stays inside"
    );
    assert_eq!(
        scope_of(json!({ "command": "cd /etc && ls" })),
        WorkspaceScope::Outside,
        "a cd out of the workspace leaves it, like the local hook"
    );
    assert_eq!(
        scope_of(json!({ "command": "cat /etc/hosts" })),
        WorkspaceScope::Outside,
        "an absolute outside path token leaves it"
    );
    assert_eq!(
        scope_of(json!({ "command": "cat ../outside.txt" })),
        WorkspaceScope::Outside,
        "a parent reference resolves out of the workspace"
    );
    assert_eq!(
        scope_of(json!({ "command": "echo $OPENBUTLER_DATA_DIR" })),
        WorkspaceScope::State,
        "the data-dir variable is the state set, never downgraded"
    );
    assert_eq!(
        scope_of(json!({ "command": "ls", "cwd": "/etc" })),
        WorkspaceScope::Outside,
        "an outside cwd decides before the text is read"
    );
}
