//! Origin subscriptions: which executor is listening for which origin.
//!
//! In-memory only (spec: remote client executor, faz8a task 3): the
//! registry never persists and never holds secrets — a slot exists
//! exactly while the origin's connection does. One live executor per
//! origin: a newer subscribe from the **same account** displaces the
//! older handle, which closes its channel, so the displaced pump exits
//! on its next receive instead of stealing jobs. A subscribe from a
//! different account never displaces: the claim the connection proved
//! at admission owns the origin until its pump ends.

pub mod classify;
pub mod credential;
pub mod dial;
pub mod entry;
pub mod lifecycle;
pub mod offer;
pub mod registry;
pub mod routing;
pub mod update;

/// The pinned failure for a workspace whose origin never answers
/// (spec: remote client executor, faz8a task 5) — produced at route
/// time and reused verbatim when a classify probe dies mid-flight.
pub const MISSING_ORIGIN_SENTENCE: &str = "The origin machine for this workspace is offline: start its executor with openbutler executor start.";

/// No common wire version at hello because the executor is behind
/// (packaging spec section 7): the sentence names its fix.
pub const HELLO_REFUSED_EXECUTOR_STALE: &str = "No common executor protocol version. Update the executor (openbutler executor update), then reconnect.";
/// No common wire version at hello because the daemon is behind:
/// updating the executor can never fix this direction.
pub const HELLO_REFUSED_DAEMON_STALE: &str =
    "No common executor protocol version. Update the daemon, then reconnect.";

/// The wire versions this daemon speaks on the executor door. The
/// executor negotiates against this range at hello; widening it is
/// the one place a future protocol version joins.
pub const PROTOCOL_MIN: u32 = openbutler_protocol::DAEMON_PROTOCOL_VERSION;
/// See [`PROTOCOL_MIN`].
pub const PROTOCOL_MAX: u32 = openbutler_protocol::DAEMON_PROTOCOL_VERSION;

/// The output frame cap: chunks never grow past this many bytes
/// (char-boundary safe - see `bounded_chunks`).
pub(super) const OUTPUT_CHUNK_CHARS: usize = 4096;

/// The refusal for a machine that never signed in (faz8b task2,
/// verbatim in the plan).
pub const NO_SIGN_IN: &str =
    "The executor has no sign-in on this machine. Run openbutler login first.";

pub use dial::dial_and_subscribe;
pub use lifecycle::{LifecycleStatus, lock_path, pid_path, serve, shutdown, status};
pub use registry::{
    OriginBinding, OriginHandle, OriginRegistry, SubscribeOutcome, drain_waiters, registry,
};
pub use routing::{RouteDecision, binding_allows, route_origin};

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    use openbutler_protocol::job::{ClassifyRequest, JOB_RESULT, JobOffer, ScopeAnswer};
    use serde_json::Value;
    use tokio::sync::mpsc;

    use super::classify::classify_probe;
    use super::offer::run_offered_job;

    /// The offered root is declared by the daemon side; this machine
    /// validates it where the files are. A root that does not exist
    /// here answers failed without ever spawning.
    #[tokio::test]
    async fn an_offered_workspace_that_does_not_exist_here_never_runs() {
        let (tx, mut rx) = mpsc::channel(4);
        let stop = Arc::new(AtomicBool::new(false));
        let registry: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let missing = std::env::temp_dir()
            .join("ob-executor-missing-root-xyzzy")
            .display()
            .to_string();
        let offer = JobOffer {
            job_id: "job-missing-root".to_owned(),
            session_id: "ses-TEST000001".to_owned(),
            seq: 0,
            tool: "execute_command".to_owned(),
            input: serde_json::json!({ "command": "echo must-not-run" }),
            cwd: None,
            workspace_root: missing,
            timeout_seconds: 5,
            account: "usr-TEST000001".to_owned(),
            fingerprint: String::new(),
        };
        run_offered_job(offer, &std::env::temp_dir(), &tx, stop, &registry).await;
        let frame = rx.try_recv().expect("the terminal result frame");
        let request: openbutler_protocol::envelope::DaemonRequest =
            serde_json::from_slice(frame.trim_ascii()).expect("frame parses");
        assert_eq!(request.action, JOB_RESULT);
        assert_eq!(request.payload["state"], "failed");
        let error = request.payload["error"].as_str().expect("error text");
        assert!(error.contains("does not exist"), "error: {error}");
    }

    /// Classification is computed where the files are: the catalog
    /// scope hooks over this machine's own roots answer inside,
    /// outside, and unknown for an unlisted tool.
    #[test]
    fn classify_probe_answers_from_the_local_catalog() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ob-executor-classify-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("root");
        let data = std::env::temp_dir().join(format!(
            "ob-executor-classify-data-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&data).expect("data dir");
        let probe = |tool: &str, input: Value| ClassifyRequest {
            tool: tool.to_owned(),
            input,
            cwd: None,
            workspace_root: root.display().to_string(),
            account: "usr-TEST000001".to_owned(),
            session_id: "ses-TEST000001".to_owned(),
        };

        assert_eq!(
            classify_probe(
                &probe("file_read", serde_json::json!({ "path": "hello.txt" })),
                &data
            ),
            ScopeAnswer::Workspace,
            "an inside read classifies inside"
        );
        assert_eq!(
            classify_probe(
                &probe(
                    "execute_command",
                    serde_json::json!({ "command": "cat ../secret" })
                ),
                &data
            ),
            ScopeAnswer::Outside,
            "an escaping shell call classifies outside"
        );
        assert_eq!(
            classify_probe(&probe("no_such_tool", serde_json::json!({})), &data),
            ScopeAnswer::Unknown,
            "an unlisted tool never classifies inside"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&data);
    }
}
