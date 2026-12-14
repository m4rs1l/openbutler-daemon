//! Call routing and termination: where a sidecar event goes, and how a
//! call ends — clean finish, timeout, cancellation, or process death.
//!
//! Invariants: the routes map is the single delivery authority (whoever
//! removes a route delivers its terminal outcome), the slot release
//! happens exactly once per sent call, and `sent`/`aborted` are only
//! mutated under the writer lock so pump, cancel and expiry can never
//! disagree about whether a call went out.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use openbutler_protocol::sidecar::{SidecarCommand, SidecarEvent};
use tokio::sync::mpsc;

use super::{DoorError, DoorState, Lane, SidecarDoor, now_ms};

/// One registered call: its event channel plus lifecycle flags.
pub(crate) struct Route {
    pub(crate) tx: mpsc::Sender<Result<SidecarEvent, DoorError>>,
    pub(crate) control: Arc<Control>,
}

pub(crate) struct Control {
    pub(crate) lane: Lane,
    sent: AtomicBool,
    aborted: AtomicBool,
    released: AtomicBool,
    last_event_ms: AtomicU64,
}

impl Control {
    pub(crate) fn new(lane: Lane) -> Arc<Self> {
        Arc::new(Self {
            lane,
            sent: AtomicBool::new(false),
            aborted: AtomicBool::new(false),
            released: AtomicBool::new(false),
            last_event_ms: AtomicU64::new(0),
        })
    }

    pub(crate) fn is_sent(&self) -> bool {
        self.sent.load(Ordering::Acquire)
    }

    pub(crate) fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }

    /// Under the writer lock: clear the call for sending.
    pub(crate) fn mark_sent(&self) {
        self.sent.store(true, Ordering::Release);
    }

    /// Under the writer lock: forbid sending forever (cancelled or
    /// expired while queued).
    pub(crate) fn mark_aborted(&self) {
        self.aborted.store(true, Ordering::Release);
    }

    pub(crate) fn note_event(&self) {
        self.last_event_ms.store(now_ms(), Ordering::Release);
    }

    pub(crate) fn last_event_ms(&self) -> u64 {
        self.last_event_ms.load(Ordering::Acquire)
    }

    /// True exactly once, so the slot counters drop exactly once.
    pub(crate) fn try_release(&self) -> bool {
        self.released
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

pub(crate) fn event_id(event: &SidecarEvent) -> Option<&str> {
    match event {
        SidecarEvent::Ready(_) => None,
        SidecarEvent::TextDelta { id, .. }
        | SidecarEvent::ReasoningDelta { id, .. }
        | SidecarEvent::ToolCall { id, .. }
        | SidecarEvent::Object { id, .. }
        | SidecarEvent::Usage { id, .. }
        | SidecarEvent::Finish { id, .. }
        | SidecarEvent::Error { id, .. } => Some(id),
        SidecarEvent::McpTools { request_id, .. } | SidecarEvent::McpResult { request_id, .. } => {
            Some(request_id)
        }
        // Relay traffic carries no call id: route_event handles it
        // before request-id matching.
        SidecarEvent::HostData { .. }
        | SidecarEvent::HostClose { .. }
        | SidecarEvent::McpProgress { .. } => None,
    }
}

impl SidecarDoor {
    pub(crate) async fn has_route(&self, id: &str) -> bool {
        self.inner.routes.lock().await.contains_key(id)
    }

    /// Deliver one event to its call. `finish` and `error` events close
    /// the stream afterwards — a structured provider error ends the call
    /// without becoming a door error.
    pub(crate) async fn route_event(&self, event: SidecarEvent) {
        // Origin-relay traffic is session-scoped, not call-scoped:
        // bytes and closes go straight to the relay hub, which
        // owns the session registry.
        match &event {
            SidecarEvent::HostData {
                session_id,
                data_base64,
            } => {
                crate::executor::relay::hub().route_from_sidecar_data(session_id, data_base64);
                return;
            }
            SidecarEvent::HostClose { session_id } => {
                crate::executor::relay::hub().route_from_sidecar_close(session_id);
                return;
            }
            // MCP progress is call-scoped chatter: it goes to the
            // sink registered for that call (if any) as a live line
            // and never touches the waiter — only mcp-result ends
            // the call.
            SidecarEvent::McpProgress {
                request_id,
                progress,
                total,
                message,
            } => {
                let sink = self
                    .inner
                    .mcp_progress_sinks
                    .lock()
                    .await
                    .get(request_id)
                    .cloned();
                if let Some(sink) = sink {
                    let line = match message
                        .as_deref()
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                    {
                        Some(text) => text.to_owned(),
                        None => match total.filter(|value| *value > 0.0) {
                            Some(total) => format!("{progress}/{total}"),
                            None => format!("{progress}"),
                        },
                    };
                    sink.on_output(&format!("{line}\n"));
                }
                return;
            }
            _ => {}
        }
        let Some(id) = event_id(&event).map(str::to_owned) else {
            return;
        };
        // MCP request/response traffic rides the same door but no call
        // route: complete the waiter by request id before call routing.
        {
            let pending = self.inner.mcp_pending.lock().await.remove(&id);
            if let Some(sender) = pending {
                let mapped = match &event {
                    SidecarEvent::Error { kind, message, .. } => Err(DoorError::Io(
                        message
                            .clone()
                            .unwrap_or_else(|| format!("sidecar MCP error ({kind:?})")),
                    )),
                    _ => Ok(event),
                };
                let _ = sender.send(mapped);
                return;
            }
        }
        let (tx, control) = {
            let routes = self.inner.routes.lock().await;
            let Some(route) = routes.get(id.as_str()) else {
                return; // late event after cancel or termination: drop it
            };
            (route.tx.clone(), route.control.clone())
        };
        control.note_event();
        let closes = matches!(
            event,
            SidecarEvent::Finish { .. } | SidecarEvent::Error { .. }
        );
        let _ = tx.send(Ok(event)).await;
        if closes {
            self.finish_call(&id).await;
        }
    }

    /// A clean end: close the channel (no error) and free the slot.
    pub(crate) async fn finish_call(&self, id: &str) {
        let route = { self.inner.routes.lock().await.remove(id) };
        if let Some(route) = route {
            drop(route.tx);
            self.release(&route.control).await;
        }
    }

    /// A failed end: deliver the terminal error, then free the slot.
    pub(crate) async fn fail_call(&self, id: &str, error: DoorError) {
        let route = { self.inner.routes.lock().await.remove(id) };
        if let Some(route) = route {
            self.emit_call_failure(id, &error);
            let _ = route.tx.send(Err(error)).await;
            drop(route.tx);
            self.release(&route.control).await;
        }
    }

    /// One failed call as a log record: the timeout events are named
    /// after the window that closed; everything else lands as
    /// `door.call_failed` with the error's own text and the call id.
    fn emit_call_failure(&self, id: &str, error: &DoorError) {
        let (event, code) = match error {
            DoorError::FirstEventTimeout => ("door.first_event_timeout", "FirstEventTimeout"),
            DoorError::InterEventTimeout => ("door.inter_event_timeout", "InterEventTimeout"),
            DoorError::QueueTimeout(_) => ("door.queue_timeout", "QueueTimeout"),
            _ => ("door.call_failed", ""),
        };
        let mut fields = serde_json::Map::new();
        fields.insert(
            "description".to_owned(),
            serde_json::json!(error.to_string()),
        );
        fields.insert("code".to_owned(), serde_json::json!(code));
        fields.insert("call".to_owned(), serde_json::json!(id));
        self.inner.log.error(event, fields);
    }

    /// Fail every live call — process death and protocol violations both
    /// end the door for everyone.
    pub(crate) async fn fail_all(&self, error: DoorError) {
        // MCP waiters are not call routes: fail them with the same
        // terminal error so no mcp.list/mcp.call hangs on a dead child.
        let mcp_waiters: Vec<tokio::sync::oneshot::Sender<Result<SidecarEvent, DoorError>>> = {
            let mut guard = self.inner.mcp_pending.lock().await;
            guard.drain().map(|(_, sender)| sender).collect()
        };
        for sender in mcp_waiters {
            let _ = sender.send(Err(error.clone()));
        }
        let routes: Vec<Route> = {
            let mut guard = self.inner.routes.lock().await;
            guard.drain().map(|(_, route)| route).collect()
        };
        for route in routes {
            let _ = route.tx.send(Err(error.clone())).await;
            drop(route.tx);
            self.release(&route.control).await;
        }
    }

    /// Queued calls never went out: forbid them from reaching a
    /// replacement child, which could not route their events anyway.
    async fn abandon_queue(&self) {
        for entry in self.inner.queue.drain_all() {
            entry.control.mark_aborted();
        }
    }

    /// Best-effort exit status of the child that just ended, kept for the
    /// diagnosis of the next failure.
    async fn observe_exit(&self) {
        let status = self.wait_current_child(Duration::from_millis(250)).await;
        self.record_exit(status);
    }

    pub(crate) async fn on_child_eof(&self) {
        self.inner.state.send_replace(DoorState::Dead);
        self.fail_all(DoorError::ProcessExited).await;
        self.abandon_queue().await;
        self.observe_exit().await;
    }

    pub(crate) async fn on_protocol_violation(&self, error: DoorError) {
        // Dead first so no pump admits anything while we tear down.
        self.inner.state.send_replace(DoorState::Dead);
        self.fail_all(error).await;
        self.abandon_queue().await;
        let status = self.kill_current_child().await;
        self.record_exit(status);
    }

    /// Cancel one call: never-sent calls are forbidden from ever going
    /// out; sent calls get the cancel command and free their slot.
    pub(crate) async fn cancel_call(&self, id: &str) {
        let route = { self.inner.routes.lock().await.remove(id) };
        self.inner.queue.remove(id);
        let Some(route) = route else {
            return; // already terminal
        };
        let control = route.control.clone();
        drop(route.tx);
        let was_sent = {
            let mut guard = self.inner.writes.lock().await;
            match guard.as_mut() {
                Some(writes) if control.is_sent() => {
                    if let Ok(line) =
                        serde_json::to_string(&SidecarCommand::Cancel { id: id.to_owned() })
                    {
                        let _ = writes.write_line(&line).await;
                    }
                    true
                }
                _ => {
                    control.mark_aborted();
                    false
                }
            }
        };
        if was_sent {
            self.release(&control).await;
        }
    }

    /// Queue expiry: only a call that never went out can expire, and
    /// expiry forbids it from going out from here on.
    pub(crate) async fn expire_unsent(&self, id: &str, control: &Control) {
        let expired = {
            // The guard is the critical section; it is never touched.
            let _writes = self.inner.writes.lock().await;
            if control.is_sent() || control.is_aborted() {
                false
            } else {
                control.mark_aborted();
                true
            }
        };
        if !expired {
            return;
        }
        let route = { self.inner.routes.lock().await.remove(id) };
        self.inner.queue.remove(id);
        if let Some(route) = route {
            let error = DoorError::QueueTimeout(self.inner.config.queue_max_wait);
            self.emit_call_failure(id, &error);
            let _ = route.tx.send(Err(error)).await;
            drop(route.tx);
        }
    }

    /// The event watchdog: the first-event window starts at send, then
    /// the quiet window runs per event — every routed event (text,
    /// reasoning, tool call, usage) resets it via `note_event`, so a
    /// steadily streaming call never trips it however long it runs,
    /// and only true silence longer than the window ends the call.
    /// A call nobody routes anymore has ended, and the watchdog exits.
    pub(crate) async fn watch_events(
        &self,
        id: String,
        control: Arc<Control>,
        first: Duration,
        inter: Duration,
    ) {
        tokio::time::sleep(first).await;
        if !self.has_route(&id).await {
            return;
        }
        if control.last_event_ms() == 0 {
            self.fail_call(&id, DoorError::FirstEventTimeout).await;
            return;
        }
        let inter_ms = u64::try_from(inter.as_millis()).unwrap_or(u64::MAX);
        loop {
            tokio::time::sleep(inter).await;
            if !self.has_route(&id).await {
                return;
            }
            let last = control.last_event_ms();
            if last == 0 || now_ms().saturating_sub(last) >= inter_ms {
                self.fail_call(&id, DoorError::InterEventTimeout).await;
                return;
            }
        }
    }

    /// End the process and mark the door dead (supervisor paths). The
    /// door stays usable: the next call spawns a replacement.
    pub(crate) async fn kill_child(&self) {
        self.abandon_queue().await;
        let status = self.kill_current_child().await;
        self.inner.state.send_replace(DoorState::Dead);
        self.record_exit(status);
    }

    /// Free a sent call's slot exactly once and look for queued work.
    async fn release(&self, control: &Control) {
        if !control.is_sent() || !control.try_release() {
            return;
        }
        // Completion is activity: the between-calls idle clock runs
        // from the last call that ended, not the last that started.
        self.touch();
        if control.lane == Lane::Background {
            let previous = self
                .inner
                .background_inflight
                .fetch_sub(1, Ordering::AcqRel);
            debug_assert!(previous > 0, "background inflight underflow");
        }
        let previous = self.inner.inflight.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(previous > 0, "inflight underflow");
        // Wake the admission loop — never pump from here: that would make
        // release → pump → fail_call → release an async cycle.
        self.inner.admit.notify_one();
    }
}
