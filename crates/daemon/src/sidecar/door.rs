//! The door itself: spawn, admission, calls and cancellation.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use openbutler_protocol::sidecar::{
    McpListedServer, McpServerDef, SIDECAR_PROTOCOL_VERSION, SidecarCall, SidecarCommand,
    SidecarEvent, SidecarReady,
};
use serde_json::json;
use tokio::sync::{Mutex, mpsc};

use super::codec;
use super::config::DoorConfig;
use super::error::DoorError;
use super::process;
use super::queue::{self, Entry};
use super::route::{Control, Route};
use super::supervisor;
use super::supervisor::DoorState;
use super::{Lane, now_ms};

/// The shared interior of the door.
pub(crate) struct DoorInner {
    pub(crate) config: DoorConfig,
    /// The providers the live child announced; refreshed on every spawn.
    pub(crate) providers: Mutex<Vec<String>>,
    pub(crate) state: tokio::sync::watch::Sender<DoorState>,
    /// The live child, when one is up. A killed or crashed child leaves
    /// `None`-worth of work behind: the next call spawns a replacement.
    pub(crate) writes: Mutex<Option<process::ChildWriter>>,
    /// The live child's kill/wait handle, in its own slot: ending
    /// the process must never queue behind the writer lock, which a
    /// wedged stdin write holds until its own deadline fires.
    pub(crate) child: Mutex<Option<process::ChildHandle>>,
    /// Bumped on every spawn. A task from an older generation must never
    /// touch the current one's state.
    pub(crate) generation: AtomicU64,
    /// Serializes spawns so ten callers after a death start one child.
    pub(crate) spawn_lock: Mutex<()>,
    /// The newest bytes of the current child's stderr, kept so a death
    /// can be explained instead of guessed at.
    pub(crate) stderr_tail: Arc<std::sync::Mutex<String>>,
    /// How the most recent child ended, when the door saw it.
    pub(crate) last_exit: std::sync::Mutex<Option<String>>,
    /// One child, one exit record: whichever observer sees the death first
    /// (the kill path or the stream EOF) logs it; the other still refreshes
    /// `last_exit` but stays silent. Reset at the start of every spawn.
    pub(crate) exit_recorded: AtomicBool,
    /// call id → its route; whoever removes a route delivers its
    /// terminal outcome, and late events after cancel find nothing.
    pub(crate) routes: Mutex<HashMap<String, Route>>,
    /// MCP request id → its waiter: discovery and calls are plain
    /// request/response traffic on the same door, outside the call
    /// admission lane.
    pub(crate) mcp_pending:
        Mutex<HashMap<String, tokio::sync::oneshot::Sender<Result<SidecarEvent, DoorError>>>>,
    /// MCP request id -> the live-output sink that call's progress
    /// lines go to. Registered only while the call runs; progress
    /// for an unregistered id is dropped by the router.
    pub(crate) mcp_progress_sinks: Mutex<HashMap<String, Arc<dyn crate::tool_call::OutputSink>>>,
    pub(crate) mcp_seq: AtomicU64,
    pub(crate) inflight: AtomicUsize,
    pub(crate) background_inflight: AtomicUsize,
    pub(crate) queue: queue::Queue,
    pub(crate) last_used_ms: AtomicU64,
    /// Wakes the single admission loop: new work, a freed slot, or any
    /// other event that could let a queued call go out.
    pub(crate) admit: tokio::sync::Notify,
    /// The host-wide logger: transport lifecycle (spawn, exit, call
    /// failures) is written here — the gaps the production diagnosis exposed.
    pub(crate) log: crate::logging::Logger,
}

/// The door handle: cheap to clone, one per caller.
#[derive(Clone)]
/// The live sidecar connection: one process, framed JSON both ways.
pub struct SidecarDoor {
    pub(crate) inner: Arc<DoorInner>,
}

impl std::fmt::Debug for SidecarDoor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SidecarDoor")
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

/// One admission attempt's outcome, decided under the writer lock and
/// carried out after it is released.
enum Admit {
    Stop,
    Continue,
    Fail { id: String, error: DoorError },
    Sent { id: String, control: Arc<Control> },
}

/// One in-flight call: events until the stream ends (or a terminal
/// door error).
pub struct CallStream {
    rx: mpsc::Receiver<Result<SidecarEvent, DoorError>>,
    door: SidecarDoor,
    id: String,
    cancelled: bool,
    cancel_reported: bool,
}

impl std::fmt::Debug for CallStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallStream")
            .field("id", &self.id)
            .field("cancelled", &self.cancelled)
            .finish_non_exhaustive()
    }
}

impl SidecarDoor {
    /// Build the door and spawn the first child.
    pub async fn spawn(
        config: DoorConfig,
        log: crate::logging::Logger,
    ) -> Result<(Self, SidecarReady), DoorError> {
        let (state, _state_rx) = tokio::sync::watch::channel(DoorState::Dead);
        let inner = Arc::new(DoorInner {
            config,
            providers: Mutex::new(Vec::new()),
            state,
            writes: Mutex::new(None),
            child: Mutex::new(None),
            generation: AtomicU64::new(0),
            spawn_lock: Mutex::new(()),
            stderr_tail: Arc::new(std::sync::Mutex::new(String::new())),
            last_exit: std::sync::Mutex::new(None),
            exit_recorded: AtomicBool::new(false),
            routes: Mutex::new(HashMap::new()),
            mcp_pending: Mutex::new(HashMap::new()),
            mcp_progress_sinks: Mutex::new(HashMap::new()),
            mcp_seq: AtomicU64::new(0),
            inflight: AtomicUsize::new(0),
            background_inflight: AtomicUsize::new(0),
            queue: queue::Queue::new(),
            last_used_ms: AtomicU64::new(now_ms()),
            admit: tokio::sync::Notify::new(),
            log,
        });
        let door = Self { inner };
        let ready = door.spawn_child().await?;
        Ok((door, ready))
    }

    /// Start one child, install it and run its three tasks. Called at
    /// boot and again on demand after an idle kill or a crash — the two
    /// paths are deliberately the same one.
    async fn spawn_child(&self) -> Result<SidecarReady, DoorError> {
        // Cold-start timing: spawn to ready, logged on the spawned
        // record so the spawn timeout is tuned by measurement, not
        // by guesswork.
        let started = std::time::Instant::now();
        // A new child starts unrecorded: its own death logs once.
        self.inner.exit_recorded.store(false, Ordering::Release);
        let config = self.inner.config.clone();
        let spawned = process::spawn(&config, Arc::clone(&self.inner.stderr_tail)).await;
        let (writer, stdout) = match spawned {
            Ok(pair) => pair,
            Err(error) => {
                self.emit_spawn_failed(&error, "SpawnFailed");
                return Err(error);
            }
        };
        let (events_tx, mut events_rx) = mpsc::channel::<Result<SidecarEvent, DoorError>>(64);
        tokio::spawn(codec::read_stdout(stdout, events_tx, config.line_cap));

        let ready = match codec::handshake(&mut events_rx, &config).await {
            Ok(ready) => ready,
            Err(error) => {
                let _ = writer.kill().await;
                self.record_exit(writer.wait().await.ok());
                let error = self.with_stderr(error);
                self.emit_spawn_failed(&error, "HandshakeFailed");
                return Err(error);
            }
        };
        if ready.protocol_version != SIDECAR_PROTOCOL_VERSION {
            let _ = writer.kill().await;
            self.record_exit(writer.wait().await.ok());
            let error = DoorError::ProtocolVersionMismatch {
                expected: SIDECAR_PROTOCOL_VERSION,
                got: ready.protocol_version,
            };
            self.emit_spawn_failed(&error, "ProtocolVersionMismatch");
            return Err(error);
        }

        let generation = self.inner.generation.fetch_add(1, Ordering::AcqRel) + 1;
        *self.inner.providers.lock().await = ready.providers.clone();
        // Child handle first: the door is not Ready yet, so no
        // admission can write in between the two installs.
        *self.inner.child.lock().await = Some(writer.child_handle());
        *self.inner.writes.lock().await = Some(writer);
        self.inner.last_used_ms.store(now_ms(), Ordering::Relaxed);
        self.inner.state.send_replace(DoorState::Ready);
        {
            let mut fields = serde_json::Map::new();
            fields.insert("generation".to_owned(), serde_json::json!(generation));
            fields.insert(
                "startup_ms".to_owned(),
                serde_json::json!(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)),
            );
            self.inner.log.info("sidecar.spawned", fields);
        }

        let router = self.clone();
        tokio::spawn(async move { router.run_router(events_rx, generation).await });
        let watch = self.clone();
        tokio::spawn(supervisor::run(
            watch,
            self.inner.state.subscribe(),
            generation,
        ));
        let admitter = self.clone();
        tokio::spawn(async move { admitter.run_admitter(generation).await });
        Ok(ready)
    }

    /// One child's stdout loop. A stale generation must never mark the
    /// door dead: it belongs to a process that is already gone.
    async fn run_router(
        &self,
        mut events_rx: mpsc::Receiver<Result<SidecarEvent, DoorError>>,
        generation: u64,
    ) {
        loop {
            match events_rx.recv().await {
                None => {
                    if self.is_current(generation) {
                        self.on_child_eof().await;
                    }
                    return;
                }
                Some(Ok(event)) => {
                    if matches!(event, SidecarEvent::Ready(_)) {
                        continue; // only the handshake consumes ready
                    }
                    if !self.is_current(generation) {
                        return;
                    }
                    self.route_event(event).await;
                }
                Some(Err(violation)) => {
                    if self.is_current(generation) {
                        self.on_protocol_violation(violation).await;
                    }
                    return;
                }
            }
        }
    }

    /// One child's admission loop: the single owner of "may this queued
    /// call go out now". Everything else only notifies it, so admission
    /// is serialized without holding locks across tasks.
    async fn run_admitter(&self, generation: u64) {
        let mut state_rx = self.inner.state.subscribe();
        loop {
            if !self.is_current(generation) {
                return;
            }
            self.pump().await;
            tokio::select! {
                _ = self.inner.admit.notified() => {}
                changed = state_rx.changed() => {
                    if changed.is_err() || *state_rx.borrow() == DoorState::Dead {
                        return;
                    }
                }
            }
        }
    }

    /// The current state.
    pub fn state(&self) -> DoorState {
        *self.inner.state.borrow()
    }

    /// True while `generation` is the live child.
    pub(crate) fn is_current(&self, generation: u64) -> bool {
        self.inner.generation.load(Ordering::Acquire) == generation
    }

    /// The tail of the current child's stderr, for diagnosis.
    pub fn last_stderr(&self) -> Option<String> {
        process::tail_text(&self.inner.stderr_tail)
    }

    /// How the most recent child ended, when the door saw it.
    pub fn last_exit(&self) -> Option<String> {
        self.inner
            .last_exit
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    pub(crate) fn record_exit(&self, status: Option<std::process::ExitStatus>) {
        let text = status.as_ref().map(ToString::to_string);
        if let Some(text) = &text
            && let Ok(mut slot) = self.inner.last_exit.lock()
        {
            *slot = Some(text.clone());
        }
        // Whichever observer arrives first logs the death; the other one
        // has already refreshed `last_exit` above.
        if self.inner.exit_recorded.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut fields = serde_json::Map::new();
        match &text {
            Some(text) => {
                fields.insert(
                    "description".to_owned(),
                    serde_json::json!(format!("The model process ended: {text}")),
                );
                fields.insert("status".to_owned(), serde_json::json!(text));
                self.inner.log.info("sidecar.exited", fields);
            }
            None => {
                fields.insert(
                    "description".to_owned(),
                    serde_json::json!("The model process ended without a status."),
                );
                self.inner.log.warn("sidecar.exited", fields);
            }
        }
    }

    /// Why the child would not start — the stderr tail is already
    /// attached where it applies (`with_stderr`); the code names the gate
    /// that closed.
    fn emit_spawn_failed(&self, error: &DoorError, code: &str) {
        let mut fields = serde_json::Map::new();
        fields.insert(
            "description".to_owned(),
            serde_json::json!(error.to_string()),
        );
        fields.insert("code".to_owned(), serde_json::json!(code));
        self.inner.log.error("sidecar.spawn_failed", fields);
    }

    /// Attach the child's stderr tail to a spawn failure: "why won't it
    /// start" must never be a guess.
    fn with_stderr(&self, error: DoorError) -> DoorError {
        let Some(tail) = process::tail_text(&self.inner.stderr_tail) else {
            return error;
        };
        match error {
            DoorError::HandshakeTimeout {
                window,
                detail: None,
            } => DoorError::HandshakeTimeout {
                window,
                detail: Some(tail),
            },
            DoorError::ProcessExited => {
                DoorError::SpawnFailed(format!("it exited during startup (stderr: {tail})"))
            }
            other => other,
        }
    }

    /// Make sure a child is running. An idle kill or a crash leaves the
    /// door dead; the next call brings a fresh child instead of failing
    /// after the queue wait.
    pub async fn ensure_ready(&self) -> Result<(), DoorError> {
        if self.state() == DoorState::Ready {
            return Ok(());
        }
        let _guard = self.inner.spawn_lock.lock().await;
        if self.state() == DoorState::Ready {
            return Ok(());
        }
        self.spawn_child().await.map(|_| ())
    }

    /// Queue one call and try to admit it right away. The stream carries
    /// every outcome from here: queue expiry, timeouts, cancellation,
    /// provider errors, process death.
    pub async fn call(&self, lane: Lane, call: SidecarCall) -> Result<CallStream, DoorError> {
        self.ensure_ready().await?;
        let providers = self.inner.providers.lock().await.clone();
        if !providers.contains(&call.provider.key) {
            return Err(DoorError::ProviderNotAllowed(call.provider.key));
        }
        let id = call.id.clone();
        let (tx, rx) = mpsc::channel(64);
        let control = Control::new(lane);
        self.inner.routes.lock().await.insert(
            id.clone(),
            Route {
                tx,
                control: control.clone(),
            },
        );
        self.inner.queue.push(
            lane,
            Entry {
                id: id.clone(),
                call,
                control: control.clone(),
            },
        );

        // The queue deadline starts at entry; it stops mattering the
        // moment the call is sent (the expiry checks the flags).
        let watchdog = self.clone();
        let queue_id = id.clone();
        let queue_wait = self.inner.config.queue_max_wait;
        tokio::spawn(async move {
            tokio::time::sleep(queue_wait).await;
            watchdog.expire_unsent(&queue_id, &control).await;
        });

        self.inner.admit.notify_one();
        Ok(CallStream {
            rx,
            door: self.clone(),
            id,
            cancelled: false,
            cancel_reported: false,
        })
    }

    /// One MCP request/response round trip: register the waiter,
    /// write the command, await its correlating event. Process death
    /// fails every waiter through `fail_all`; the timeout is the
    /// backstop for a sidecar that never answers.
    async fn mcp_request(
        &self,
        command: SidecarCommand,
        request_id: &str,
        timeout: Duration,
    ) -> Result<SidecarEvent, DoorError> {
        self.ensure_ready().await?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.inner
            .mcp_pending
            .lock()
            .await
            .insert(request_id.to_owned(), tx);
        let line = serde_json::to_string(&command)
            .map_err(|error| DoorError::Io(format!("command encoding: {error}")))?;
        let written = {
            let mut guard = self.inner.writes.lock().await;
            match guard.as_mut() {
                Some(writes) => writes.write_line(&line).await,
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "sidecar is not running",
                )),
            }
        };
        if let Err(error) = written {
            self.inner.mcp_pending.lock().await.remove(request_id);
            return Err(DoorError::Io(error.to_string()));
        }
        self.touch();
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(DoorError::ProcessExited),
            Err(_elapsed) => {
                self.inner.mcp_pending.lock().await.remove(request_id);
                Err(DoorError::Io(
                    "timed out waiting for the sidecar MCP answer".to_owned(),
                ))
            }
        }
    }

    fn next_mcp_request_id(&self) -> String {
        let seq = self.inner.mcp_seq.fetch_add(1, Ordering::AcqRel) + 1;
        format!("mcp-{seq}")
    }

    /// Discover one account's MCP tools through the sidecar pool.
    /// The pool connects lazily (first discovery pays the spawn);
    /// a server that cannot connect reports its own error entry.
    pub async fn mcp_list(
        &self,
        account_key: &str,
        servers: Vec<McpServerDef>,
    ) -> Result<Vec<McpListedServer>, DoorError> {
        let request_id = self.next_mcp_request_id();
        let command = SidecarCommand::McpList {
            request_id: request_id.clone(),
            account_key: account_key.to_owned(),
            servers,
        };
        match self
            .mcp_request(command, &request_id, Duration::from_secs(60))
            .await?
        {
            SidecarEvent::McpTools { servers, .. } => Ok(servers),
            _ => Err(DoorError::ProtocolViolation(
                "unexpected sidecar answer to mcp.list".to_owned(),
            )),
        }
    }

    /// Invoke one MCP tool through the sidecar pool. The caller has
    /// already gated the call; this is transport only.
    #[allow(
        clippy::too_many_arguments,
        reason = "one transport call: account, definitions, target, arguments, timeout and the progress sink"
    )]
    pub async fn mcp_call(
        &self,
        account_key: &str,
        servers: Vec<McpServerDef>,
        server_id: &str,
        tool: &str,
        arguments: serde_json::Value,
        timeout: Duration,
        progress_sink: Option<Arc<dyn crate::tool_call::OutputSink>>,
    ) -> Result<serde_json::Value, DoorError> {
        let request_id = self.next_mcp_request_id();
        let command = SidecarCommand::McpCall {
            request_id: request_id.clone(),
            account_key: account_key.to_owned(),
            servers,
            server_id: server_id.to_owned(),
            tool: tool.to_owned(),
            arguments,
            timeout_ms: Some(timeout.as_millis() as u64),
        };
        if let Some(sink) = &progress_sink {
            self.inner
                .mcp_progress_sinks
                .lock()
                .await
                .insert(request_id.clone(), Arc::clone(sink));
        }
        let answer = self
            .mcp_request(command, &request_id, timeout + Duration::from_secs(5))
            .await;
        if progress_sink.is_some() {
            self.inner
                .mcp_progress_sinks
                .lock()
                .await
                .remove(&request_id);
        }
        match answer? {
            SidecarEvent::McpResult { result, .. } => Ok(result),
            _ => Err(DoorError::ProtocolViolation(
                "unexpected sidecar answer to mcp.call".to_owned(),
            )),
        }
    }

    /// Writes one unsolicited host-relay command (origin MCP
    /// bytes or a session close) without a waiter: the sidecar's
    /// relay transports consume these in their message pump.
    pub async fn send_host_command(&self, command: SidecarCommand) -> Result<(), DoorError> {
        self.ensure_ready().await?;
        let line = serde_json::to_string(&command)
            .map_err(|error| DoorError::Io(format!("command encoding: {error}")))?;
        let mut guard = self.inner.writes.lock().await;
        match guard.as_mut() {
            Some(writes) => writes
                .write_line(&line)
                .await
                .map_err(|error| DoorError::Io(error.to_string())),
            None => Err(DoorError::Io("sidecar is not running".to_owned())),
        }
    }

    /// Admit queued calls while there is room: capacity check, claim and
    /// write form one critical section under the writer lock, so pump,
    /// cancel and expiry never disagree about a call. Only the admission
    /// loop calls this.
    pub(crate) async fn pump(&self) {
        loop {
            match self.admit_one().await {
                Admit::Stop => return,
                Admit::Continue => {}
                Admit::Fail { id, error } => self.fail_call(&id, error).await,
                Admit::Sent { id, control } => {
                    self.touch();
                    let watchdog = self.clone();
                    let first = self.inner.config.first_event_timeout;
                    let inter = self.inner.config.inter_event_timeout;
                    tokio::spawn(async move {
                        watchdog.watch_events(id, control, first, inter).await;
                    });
                }
            }
        }
    }

    /// One admission attempt. The writer lock is held for the whole
    /// check-claim-write section and never left behind on an early
    /// return, because every exit drops the guard before the caller
    /// awaits anything else.
    async fn admit_one(&self) -> Admit {
        if self.state() != DoorState::Ready {
            return Admit::Stop;
        }
        let mut guard = self.inner.writes.lock().await;
        let Some(writes) = guard.as_mut() else {
            return Admit::Stop;
        };
        let total = self.inner.inflight.load(Ordering::Acquire);
        let background = self.inner.background_inflight.load(Ordering::Acquire);
        let Some(entry) =
            self.inner
                .queue
                .pop_next(total, background, self.inner.config.concurrency)
        else {
            return Admit::Stop;
        };
        let line = match serde_json::to_string(&SidecarCommand::Call(Box::new(entry.call.clone())))
        {
            Ok(line) => line,
            Err(error) => {
                return Admit::Fail {
                    id: entry.id,
                    error: DoorError::Io(format!("command encoding: {error}")),
                };
            }
        };
        if entry.control.is_sent() || entry.control.is_aborted() {
            return Admit::Continue; // cancelled or expired while queued
        }
        if entry.control.lane == Lane::Background {
            self.inner
                .background_inflight
                .fetch_add(1, Ordering::AcqRel);
        }
        self.inner.inflight.fetch_add(1, Ordering::AcqRel);
        entry.control.mark_sent();
        if writes.write_line(&line).await.is_err() {
            // The pipe is gone: killing ends the process and the router's
            // EOF fails every route with ProcessExited.
            let _ = writes.kill().await;
        }
        Admit::Sent {
            id: entry.id,
            control: entry.control,
        }
    }

    /// Clone the live child's kill/wait handle out of its slot. The
    /// slot lock is held only for the clone, never across a kill.
    async fn current_child_handle(&self) -> Option<process::ChildHandle> {
        self.inner.child.lock().await.clone()
    }

    /// Kill the live child (when one is up) and reap it, without
    /// touching the writer lock. Returns its exit status.
    pub(crate) async fn kill_current_child(&self) -> Option<std::process::ExitStatus> {
        let handle = self.current_child_handle().await?;
        let mut child = handle.lock().await;
        let _ = child.kill().await;
        child.wait().await.ok()
    }

    /// Wait up to `timeout` for the live child to exit, without
    /// touching the writer lock.
    pub(crate) async fn wait_current_child(
        &self,
        timeout: Duration,
    ) -> Option<std::process::ExitStatus> {
        let handle = self.current_child_handle().await?;
        tokio::time::timeout(timeout, async move { handle.lock().await.wait().await })
            .await
            .ok()
            .and_then(|result| result.ok())
    }

    /// Close stdin and wait for the child; the EOF rule is the portable
    /// orphan guard. A child that ignores EOF is killed after a grace.
    pub async fn shutdown(self) {
        {
            let mut guard = self.inner.writes.lock().await;
            if let Some(writes) = guard.as_mut() {
                writes.close_stdin();
            }
        }
        if self
            .wait_current_child(Duration::from_millis(700))
            .await
            .is_none()
        {
            let _ = self.kill_current_child().await;
        }
        // The router's EOF marks the door dead; nothing else is needed.
    }

    /// Admission (and, via `release`, completion) resets the
    /// between-calls idle clock. Events on a running call do not:
    /// the supervisor reads the in-flight count instead, so a call
    /// is never idle-killed mid-stream whatever its silence.
    pub(crate) fn touch(&self) {
        self.inner.last_used_ms.store(now_ms(), Ordering::Relaxed);
    }
}

impl CallStream {
    /// The next event, or `None` once the call ended. After a local
    /// cancel the stream reports `Cancelled` exactly once and stops.
    pub async fn next(&mut self) -> Option<Result<SidecarEvent, DoorError>> {
        if self.cancelled {
            if self.cancel_reported {
                return None;
            }
            self.cancel_reported = true;
            return Some(Err(DoorError::Cancelled));
        }
        self.rx.recv().await
    }

    /// Cancel this call: queued it never reaches the sidecar, in flight
    /// it gets the cancel command, and late events find no route.
    pub async fn cancel(&mut self) {
        if self.cancelled {
            return;
        }
        self.cancelled = true;
        self.door.cancel_call(&self.id).await;
    }
}

/// A call payload for tests and callers that carry no messages yet.
pub fn sidecar_call(id: &str, provider_key: &str) -> SidecarCall {
    SidecarCall {
        id: id.to_owned(),
        provider: openbutler_protocol::sidecar::SidecarProvider {
            key: provider_key.to_owned(),
            url: None,
            api_key: None,
        },
        model: "test-model".to_owned(),
        messages: json!([]),
        system: None,
        tools: Vec::new(),
        max_output_tokens: None,
        provider_options: None,
        kind: openbutler_protocol::sidecar::SidecarCallKind::Call,
        schema: None,
    }
}
