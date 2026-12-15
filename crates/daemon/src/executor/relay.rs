//! The origin MCP relay hub: hosted-process sessions between the
//! sidecar's relay transports and one origin's executor.
//!
//! The daemon opens a session by naming a locally defined server
//! on the origin; the executor spawns it and relays raw bytes.
//! This hub owns the session registry on the daemon side: open
//! waiters (completed by the pump when `host.opened` lands),
//! sidecar→origin byte routing, origin→sidecar byte routing
//! through the sidecar door, and the teardown that ends every
//! session of a disconnecting origin. The sidecar door registers
//! itself at spawn (the production `DoorExecutor`), the same
//! process-global pattern as the origin registry — one door per
//! daemon process, so one hub slot is the whole truth.
//!
//! Session ids are unguessable per open; a session whose open was
//! never answered times out into a refusal, never a hang.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use openbutler_protocol::envelope::DaemonRequest;
use openbutler_protocol::job::{
    EXECUTOR_PROTOCOL_VERSION, HOST_CLOSE, HOST_INPUT, HOST_OPEN, HostClose, HostInput, HostOpen,
};
use openbutler_protocol::sidecar::SidecarCommand;
use tokio::sync::oneshot;

use super::registry::OriginHandle;
use crate::sidecar::{DoorInner, SidecarDoor};

/// How long an executor may take to answer `host.open`.
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);

struct Session {
    origin: String,
    server_id: String,
    handle: OriginHandle,
    waiter: Option<oneshot::Sender<Result<(), String>>>,
    /// The definition content the live process was spawned with;
    /// a changed hash closes and reopens instead of reusing.
    config_hash: String,
    /// The workspace root the process is confined to; a rebind to
    /// another root on the same origin reopens under the new root.
    workspace_root: String,
}

/// The process-global relay state.
pub struct RelayHub {
    /// The origin registry, registered by the production door
    /// executor at spawn: by-origin opens (sidecar-requested relay
    /// sessions) resolve their handle here.
    registry: Mutex<Option<std::sync::Arc<crate::executor::registry::OriginRegistry>>>,
    /// Weak on purpose: the `DoorExecutor` owns the door's
    /// lifetime. A strong clone here would keep a shut-down (or
    /// test-scoped) door's child alive forever, pinning its
    /// reader tasks past the owner's own teardown.
    door: Mutex<Option<std::sync::Weak<DoorInner>>>,
    sessions: Mutex<HashMap<String, Session>>,
    logger: Mutex<Option<crate::logging::Logger>>,
}

static HUB: OnceLock<RelayHub> = OnceLock::new();

/// The one hub every door and pump in this process shares.
pub fn hub() -> &'static RelayHub {
    HUB.get_or_init(|| RelayHub {
        registry: Mutex::new(None),
        door: Mutex::new(None),
        sessions: Mutex::new(HashMap::new()),
        logger: Mutex::new(None),
    })
}

/// Drops the registered door (tests: releasing the last clone
/// lets the sidecar child exit with the test runtime).
pub fn clear_door() {
    let mut slot = hub()
        .door
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = None;
}

/// Registers the live sidecar door as the relay's downstream.
/// Called by the production `DoorExecutor` when it spawns the door.
/// Registers the origin registry for by-origin opens.
pub fn register_registry(registry: &std::sync::Arc<crate::executor::registry::OriginRegistry>) {
    let mut slot = hub()
        .registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(std::sync::Arc::clone(registry));
}

/// Drops the registered registry (tests).
pub fn clear_registry() {
    let mut slot = hub()
        .registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = None;
}

/// Registers the host logger the relay diagnostics land in.
/// Called beside [`register_door`] at door spawn; unset means
/// discarded (relay sites only fire during live turns, by when
/// the production door has registered).
pub fn register_logger(logger: crate::logging::Logger) {
    let mut slot = hub()
        .logger
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(logger);
}

pub fn register_door(door: &SidecarDoor) {
    let mut slot = hub()
        .door
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(Arc::downgrade(&door.inner));
}

fn relay_frame<T: serde::Serialize>(
    action: &str,
    payload: &T,
    session_id: &str,
) -> Option<Vec<u8>> {
    let value = serde_json::to_value(payload).ok()?;
    let mut frame = DaemonRequest::new(session_id, action);
    frame.version = EXECUTOR_PROTOCOL_VERSION;
    frame.payload = value.as_object()?.clone();
    let mut bytes = serde_json::to_vec(&frame).ok()?;
    bytes.push(b'\n');
    Some(bytes)
}

impl RelayHub {
    fn logger(&self) -> crate::logging::Logger {
        self.logger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(crate::logging::Logger::discarded)
    }

    fn door(&self) -> Option<SidecarDoor> {
        let weak = self
            .door
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        let inner = weak.upgrade()?;
        Some(SidecarDoor { inner })
    }

    fn take_waiter(
        sessions: &mut HashMap<String, Session>,
        session_id: &str,
    ) -> Option<oneshot::Sender<Result<(), String>>> {
        sessions
            .get_mut(session_id)
            .and_then(|session| session.waiter.take())
    }

    /// Opens one hosted session on `handle`'s origin and waits for
    /// the executor's answer — or reuses the live one: a session
    /// for the same (origin, server) whose definition hash and
    /// workspace root still match is returned as-is, so turns do
    /// not pay the spawn + handshake per message. A changed hash
    /// or root closes and reopens instead.
    pub async fn open_session(
        &self,
        handle: &OriginHandle,
        origin: &str,
        server_id: &str,
        workspace_root: &str,
        config_hash: &str,
        reuse: bool,
    ) -> Result<String, String> {
        if reuse {
            let sessions = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((session_id, _session)) = sessions.iter().find(|(_, s)| {
                s.origin == origin
                    && s.server_id == server_id
                    && s.config_hash == config_hash
                    && s.workspace_root == workspace_root
                    && s.waiter.is_none()
            }) {
                return Ok(session_id.clone());
            }
        }
        self.close_pair(origin, server_id).await;
        let session_id = uuid::Uuid::new_v4().simple().to_string();
        let (tx, rx) = oneshot::channel();
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                session_id.clone(),
                Session {
                    origin: origin.to_owned(),
                    server_id: server_id.to_owned(),
                    handle: handle.clone(),
                    waiter: Some(tx),
                    config_hash: config_hash.to_owned(),
                    workspace_root: workspace_root.to_owned(),
                },
            );
        let open = HostOpen {
            session_id: session_id.clone(),
            server_id: server_id.to_owned(),
            workspace_root: workspace_root.to_owned(),
        };
        let Some(frame) = relay_frame(HOST_OPEN, &open, &session_id) else {
            self.remove_session(&session_id);
            return Err("the hosted open frame could not be encoded".to_owned());
        };
        if handle.to_origin.send(frame).is_err() {
            self.remove_session(&session_id);
            return Err(
                "the origin machine went offline while opening the hosted server".to_owned(),
            );
        }
        match tokio::time::timeout(OPEN_TIMEOUT, rx).await {
            Ok(Ok(Ok(()))) => Ok(session_id),
            Ok(Ok(Err(error))) => {
                self.remove_session(&session_id);
                Err(error)
            }
            Ok(Err(_)) => Err("the hosted server session ended while opening".to_owned()),
            Err(_) => {
                self.remove_session(&session_id);
                self.send_close_to_origin(handle, &session_id);
                Err("timed out opening the hosted server on the origin machine".to_owned())
            }
        }
    }

    /// Opens a fresh session for one origin server, resolving the
    /// origin's handle through the registered registry: the
    /// sidecar requests these per HTTP connection (relay-HTTP has
    /// no reusable process session — each connection dials anew),
    /// so reuse is always off here.
    pub async fn open_session_by_origin(
        &self,
        origin: &str,
        server_id: &str,
        workspace_root: &str,
        config_hash: &str,
    ) -> Result<String, String> {
        let registry = {
            let slot = self
                .registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.clone()
        };
        let Some(registry) = registry else {
            return Err("the origin registry is not available".to_owned());
        };
        let Some(handle) = registry.get(origin) else {
            return Err(format!("origin \"{origin}\" is not connected"));
        };
        self.open_session(
            &handle,
            origin,
            server_id,
            workspace_root,
            config_hash,
            false,
        )
        .await
    }

    /// Sidecar → origin: answer one open request by opening a
    /// fresh session and reporting it back over the door. Sync
    /// entry with a detached task, exactly like the data route:
    /// awaiting the round trip inside the door router would cycle
    /// through the door's own spawn.
    pub fn answer_open_request(
        &self,
        door: SidecarDoor,
        request_id: String,
        origin: String,
        server_id: String,
        workspace_root: String,
        config_hash: String,
    ) {
        tokio::spawn(async move {
            let answer = hub()
                .open_session_by_origin(&origin, &server_id, &workspace_root, &config_hash)
                .await;
            let (session_id, error) = match answer {
                Ok(session_id) => (Some(session_id), None),
                Err(error) => (None, Some(error)),
            };
            let _ = door
                .send_host_command(SidecarCommand::HostOpened {
                    request_id,
                    session_id,
                    error,
                })
                .await;
        });
    }

    fn remove_session(&self, session_id: &str) {
        let waiter = {
            let mut sessions = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let removed = sessions.remove(session_id);
            removed.and_then(|mut session| session.waiter.take())
        };
        if let Some(waiter) = waiter {
            let _ = waiter.send(Err("the hosted server session ended".to_owned()));
        }
    }

    fn send_close_to_origin(&self, handle: &OriginHandle, session_id: &str) {
        let close = HostClose {
            session_id: session_id.to_owned(),
        };
        if let Some(frame) = relay_frame(HOST_CLOSE, &close, session_id) {
            let _ = handle.to_origin.send(frame);
        }
    }

    async fn close_pair(&self, origin: &str, server_id: &str) {
        let found: Vec<(String, OriginHandle)> = {
            let sessions = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sessions
                .iter()
                .filter(|(_, s)| s.origin == origin && s.server_id == server_id)
                .map(|(id, s)| (id.clone(), s.handle.clone()))
                .collect()
        };
        for (session_id, handle) in found {
            self.remove_session(&session_id);
            self.send_close_to_origin(&handle, &session_id);
            self.notify_sidecar_closed(&session_id, None).await;
        }
    }

    /// The pump's `host.opened` landing: completes the opener's
    /// waiter (or records the refusal sentence).
    pub fn complete_opened(
        &self,
        session_id: &str,
        ok: bool,
        error: Option<String>,
        boundary: Option<String>,
    ) {
        if ok
            && let Some(boundary) = &boundary
            && boundary == "none"
        {
            self.logger().warn(
                "relay.boundary_none",
                serde_json::json!({"session": session_id})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
        }
        let waiter = {
            let mut sessions = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Self::take_waiter(&mut sessions, session_id)
        };
        if let Some(waiter) = waiter {
            let result = if ok {
                Ok(())
            } else {
                Err(error.unwrap_or_else(|| "the hosted server failed to start".to_owned()))
            };
            let _ = waiter.send(result);
        }
    }

    /// Origin → sidecar: stdout bytes for one session's transport.
    pub async fn forward_to_sidecar(&self, session_id: &str, data_base64: &str) {
        let Some(door) = self.door() else {
            return;
        };
        if let Err(error) = door
            .send_host_command(SidecarCommand::HostData {
                session_id: session_id.to_owned(),
                data_base64: data_base64.to_owned(),
            })
            .await
        {
            self.logger().warn(
                "relay.forward_failed",
                serde_json::json!({"session": session_id, "error": error.to_string()})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
        }
    }

    /// Origin → sidecar: a hosted process ended.
    pub async fn forward_closed(&self, session_id: &str, error: Option<String>) {
        self.remove_session(session_id);
        self.notify_sidecar_closed(session_id, error).await;
    }

    async fn notify_sidecar_closed(&self, session_id: &str, error: Option<String>) {
        let Some(door) = self.door() else {
            return;
        };
        let _ = door
            .send_host_command(SidecarCommand::HostClosed {
                session_id: session_id.to_owned(),
                error,
            })
            .await;
    }

    /// Sidecar → origin: stdin bytes from a relay transport.
    pub fn route_from_sidecar_data(&self, session_id: &str, data_base64: &str) {
        let handle = {
            let sessions = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sessions
                .get(session_id)
                .map(|session| session.handle.clone())
        };
        let Some(handle) = handle else {
            return;
        };
        let input = HostInput {
            session_id: session_id.to_owned(),
            data_base64: data_base64.to_owned(),
        };
        if let Some(frame) = relay_frame(HOST_INPUT, &input, session_id) {
            let _ = handle.to_origin.send(frame);
        }
    }

    /// Sidecar → origin: a relay transport closed.
    pub fn route_from_sidecar_close(&self, session_id: &str) {
        let handle = {
            let mut sessions = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sessions.remove(session_id).map(|session| session.handle)
        };
        if let Some(handle) = handle {
            self.send_close_to_origin(&handle, session_id);
        }
    }

    /// Ends every session of one origin (its pump disconnected):
    /// waiters fail, transports close, processes are told to stop
    /// through the (already closing) origin channel's replacements
    /// never seeing them — the executor ends them with its pump.
    pub async fn close_origin(&self, origin: &str) {
        let ids: Vec<String> = {
            let sessions = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sessions
                .iter()
                .filter(|(_, s)| s.origin == origin)
                .map(|(id, _)| id.clone())
                .collect()
        };
        for session_id in ids {
            self.remove_session(&session_id);
            self.notify_sidecar_closed(
                &session_id,
                Some("the origin machine went offline".to_owned()),
            )
            .await;
        }
    }

    /// Live session count (diagnostics and tests).
    pub fn session_count(&self) -> usize {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

/// The hub's state shared behind an `Arc` for callers that hold
/// handles across awaits (the kernel's per-turn registration).
pub type SharedHub = Arc<RelayHub>;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use openbutler_protocol::envelope::DaemonRequest;
    use openbutler_protocol::job::{HOST_CLOSE, HOST_INPUT, HOST_OPEN};
    use tokio::sync::mpsc;

    fn fake_handle() -> (OriginHandle, mpsc::UnboundedReceiver<Vec<u8>>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            OriginHandle {
                to_origin: tx,
                pending: Arc::new(Mutex::new(HashMap::new())),
                outputs: Arc::new(Mutex::new(HashMap::new())),
                shell: "posix".to_owned(),
                platform: "test".to_owned(),
                sandbox: "none".to_owned(),
                hosted_servers: Vec::new(),
            },
            rx,
        )
    }

    async fn next_request(rx: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> DaemonRequest {
        let frame = rx.recv().await.expect("frame");
        serde_json::from_slice(&frame).expect("frame parses")
    }

    #[tokio::test]
    async fn sessions_route_bytes_both_ways_and_close() {
        let hub = Arc::new(RelayHub {
            registry: Mutex::new(None),
            door: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
            logger: Mutex::new(None),
        });
        let (handle, mut rx) = fake_handle();
        let opener = {
            let hub = hub.clone();
            let handle = handle.clone();
            tokio::spawn(async move {
                hub.open_session(&handle, "org-u", "echo", "/tmp", "hash-a", true)
                    .await
            })
        };
        let open = next_request(&mut rx).await;
        assert_eq!(open.action, HOST_OPEN);
        let session_id = open.payload["sessionId"]
            .as_str()
            .expect("session id")
            .to_owned();
        hub.complete_opened(&session_id, true, None, Some("none".to_owned()));
        let opened = opener.await.expect("opener task");
        assert_eq!(opened.as_deref(), Ok(session_id.as_str()));

        // Sidecar -> origin bytes ride host.input frames.
        hub.route_from_sidecar_data(&session_id, "aGk=");
        let input = next_request(&mut rx).await;
        assert_eq!(input.action, HOST_INPUT);
        assert_eq!(input.payload["dataBase64"], "aGk=");

        // Sidecar-initiated close ends the session and tells the origin.
        hub.route_from_sidecar_close(&session_id);
        let close = next_request(&mut rx).await;
        assert_eq!(close.action, HOST_CLOSE);
        assert_eq!(hub.session_count(), 0);
    }

    /// By-origin opens (sidecar-requested, one per HTTP
    /// connection) never reuse: the second open closes the first
    /// session and dials a new one, even with hash and root equal.
    #[tokio::test]
    async fn by_origin_opens_are_fresh_each_time() {
        let hub = Arc::new(RelayHub {
            registry: Mutex::new(None),
            door: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
            logger: Mutex::new(None),
        });
        let (handle, mut rx) = fake_handle();
        let registry = Arc::new(crate::executor::registry::OriginRegistry::default());
        registry.subscribe(
            "org-u",
            handle.clone(),
            crate::executor::registry::OriginBinding {
                account_id: "usr-1".to_owned(),
                session_id: "ses-1".to_owned(),
            },
        );
        *hub.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&registry));

        let opener = {
            let hub = Arc::clone(&hub);
            tokio::spawn(async move {
                hub.open_session_by_origin("org-u", "echo", "/tmp", "hash-a")
                    .await
            })
        };
        let first = next_request(&mut rx).await;
        assert_eq!(first.action, HOST_OPEN);
        let first_id = first.payload["sessionId"]
            .as_str()
            .expect("session id")
            .to_owned();
        hub.complete_opened(&first_id, true, None, Some("direct".to_owned()));
        assert_eq!(
            opener.await.expect("opener task").as_deref(),
            Ok(first_id.as_str())
        );

        let opener = {
            let hub = Arc::clone(&hub);
            tokio::spawn(async move {
                hub.open_session_by_origin("org-u", "echo", "/tmp", "hash-a")
                    .await
            })
        };
        let close = next_request(&mut rx).await;
        assert_eq!(close.action, HOST_CLOSE);
        assert_eq!(close.payload["sessionId"], first_id);
        let second = next_request(&mut rx).await;
        assert_eq!(second.action, HOST_OPEN);
        let second_id = second.payload["sessionId"]
            .as_str()
            .expect("session id")
            .to_owned();
        assert_ne!(second_id, first_id);
        hub.complete_opened(&second_id, true, None, Some("direct".to_owned()));
        assert_eq!(
            opener.await.expect("opener task").as_deref(),
            Ok(second_id.as_str())
        );
    }

    #[tokio::test]
    async fn a_matching_session_is_reused_and_a_changed_hash_reopens() {
        let hub = Arc::new(RelayHub {
            registry: Mutex::new(None),
            door: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
            logger: Mutex::new(None),
        });
        let (handle, mut rx) = fake_handle();
        let opener = {
            let hub = hub.clone();
            let handle = handle.clone();
            tokio::spawn(async move {
                hub.open_session(&handle, "org-u", "echo", "/tmp", "hash-a", true)
                    .await
            })
        };
        let open = next_request(&mut rx).await;
        assert_eq!(open.action, HOST_OPEN);
        let session_id = open.payload["sessionId"]
            .as_str()
            .expect("session id")
            .to_owned();
        hub.complete_opened(&session_id, true, None, None);
        assert_eq!(
            opener.await.expect("opener task").as_deref(),
            Ok(session_id.as_str())
        );

        // Same hash + root: the live session is returned as-is and
        // no second host.open leaves the daemon.
        let reused = hub
            .open_session(&handle, "org-u", "echo", "/tmp", "hash-a", true)
            .await
            .expect("reuse");
        assert_eq!(reused, session_id);
        assert!(rx.try_recv().is_err(), "no second open frame was sent");

        // A changed hash closes the old session and opens a new one.
        let opener = {
            let hub = hub.clone();
            let handle = handle.clone();
            tokio::spawn(async move {
                hub.open_session(&handle, "org-u", "echo", "/tmp", "hash-b", true)
                    .await
            })
        };
        let close = next_request(&mut rx).await;
        assert_eq!(close.action, HOST_CLOSE, "the old session closes first");
        let reopen = next_request(&mut rx).await;
        assert_eq!(reopen.action, HOST_OPEN);
        let new_id = reopen.payload["sessionId"]
            .as_str()
            .expect("session id")
            .to_owned();
        assert_ne!(new_id, session_id);
        hub.complete_opened(&new_id, true, None, None);
        assert_eq!(
            opener.await.expect("opener task").as_deref(),
            Ok(new_id.as_str())
        );
        assert_eq!(hub.session_count(), 1);
    }

    #[tokio::test]
    async fn a_refused_open_and_a_dead_origin_fail_the_waiter() {
        let hub = Arc::new(RelayHub {
            registry: Mutex::new(None),
            door: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
            logger: Mutex::new(None),
        });
        let (handle, mut rx) = fake_handle();
        let opener = {
            let hub = hub.clone();
            let handle = handle.clone();
            tokio::spawn(async move {
                hub.open_session(&handle, "org-u", "echo", "/tmp", "hash-a", true)
                    .await
            })
        };
        let open = next_request(&mut rx).await;
        let session_id = open.payload["sessionId"]
            .as_str()
            .expect("session id")
            .to_owned();
        hub.complete_opened(
            &session_id,
            false,
            Some("no such server on this machine".to_owned()),
            None,
        );
        let refused = opener.await.expect("opener task");
        assert_eq!(refused, Err("no such server on this machine".to_owned()));
        assert_eq!(hub.session_count(), 0, "a refused session does not linger");

        // A fresh opener whose origin disconnects mid-open fails fast
        // through close_origin instead of waiting out the timeout.
        let (handle, mut rx) = fake_handle();
        let opener = {
            let hub = hub.clone();
            let handle = handle.clone();
            tokio::spawn(async move {
                hub.open_session(&handle, "org-u", "echo", "/tmp", "hash-a", true)
                    .await
            })
        };
        let _open = next_request(&mut rx).await;
        hub.close_origin("org-u").await;
        let failed = opener.await.expect("opener task");
        assert!(failed.is_err(), "disconnect fails the open: {failed:?}");
        assert_eq!(hub.session_count(), 0);
    }
}
