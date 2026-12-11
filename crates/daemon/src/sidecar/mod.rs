//! The sidecar door: one stateless Node process, many calls.
//!
//! Layout: `codec` owns line framing and the handshake, `process` owns
//! spawning, `queue` owns lanes and admission, `route` owns event
//! routing and call termination, `supervisor` owns the state machine
//! and timers. Wire types: `openbutler_protocol::sidecar`.
//!
//! The child is a *replaceable* resource, not a one-shot. An idle kill
//! or a crash unloads it and leaves the door `Dead`; the next call
//! spawns a replacement instead of waiting for a daemon restart. Every
//! child carries a generation number so a task that belongs to an old
//! process can never mark its successor dead.

mod codec;
mod config;
mod door;
mod error;
mod process;
mod queue;
mod route;
mod supervisor;

pub use config::{DoorConfig, Lane};
pub use door::{CallStream, SidecarDoor, sidecar_call};
pub use error::DoorError;
pub use supervisor::DoorState;

/// Epoch milliseconds — the daemon-wide reading (`ledger::now_ms`), kept
/// unsigned for the idle-timer atomics.
pub(crate) fn now_ms() -> u64 {
    crate::ledger::now_ms().max(0) as u64
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    fn test_config() -> DoorConfig {
        DoorConfig {
            node_program: PathBuf::from("node"),
            node_args: Vec::new(),
            script: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/fake-sidecar.mjs"),
            mode: "ok".to_owned(),
            providers: Some(vec!["ok".to_owned()]),
            log_file: None,
            env: Vec::new(),
            spawn_timeout: Duration::from_secs(4),
            idle_kill: Duration::from_secs(3600),
            drain_max: Duration::from_millis(900),
            queue_max_wait: Duration::from_millis(2500),
            first_event_timeout: Duration::from_secs(1),
            inter_event_timeout: Duration::from_secs(1),
            concurrency: 4,
            line_cap: 64 * 1024,
        }
    }

    fn exit_count(seen: &Arc<std::sync::Mutex<Vec<String>>>) -> usize {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|line| line.contains("sidecar.exited"))
            .count()
    }

    /// One child, one exit record: `kill_child` and the stream's EOF
    /// watcher both observe the same death, and the chain must show it
    /// once - two `sidecar.exited` lines for one process end are a lie
    /// about how many processes ended.
    #[tokio::test]
    async fn one_child_death_records_exactly_one_exit() {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mirror = Arc::clone(&seen);
        let log = crate::logging::Logger::with_sink(crate::logging::Level::Info, move |line| {
            mirror.lock().unwrap().push(line.to_owned())
        });
        let (door, _ready) = SidecarDoor::spawn(test_config(), log)
            .await
            .expect("the fake sidecar must come up");
        door.kill_child().await;
        // The stream watcher observes the same death a moment later; give
        // it every chance to land a second (buggy) record.
        for _ in 0..100 {
            if exit_count(&seen) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            exit_count(&seen),
            1,
            "one death must produce one record: {:?}",
            seen.lock().unwrap()
        );
        // The diagnosis slot still serves the next failure's explanation.
        assert!(
            door.last_exit().is_some(),
            "last_exit keeps the status for diagnosis"
        );
    }
}
