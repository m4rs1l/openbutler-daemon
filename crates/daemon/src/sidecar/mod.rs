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

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use openbutler_protocol::sidecar::{
    SIDECAR_PROTOCOL_VERSION, SidecarCall, SidecarCommand, SidecarEvent, SidecarReady,
};
use serde_json::json;
use tokio::sync::{Mutex, mpsc};

mod codec;
mod process;
mod queue;
mod route;
mod supervisor;

use queue::Entry;
use route::{Control, Route};

pub use supervisor::DoorState;

/// Which lane a call belongs to: interactive work jumps queued
/// background work, and background work can never hold every slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
/// Which lane a command belongs to (call vs control).
pub enum Lane {
    Background,
    Interactive,
}

/// Everything the door needs to exist. Testable timings; production
/// values come from the daemon's configuration when that lands.
#[derive(Debug, Clone)]
/// How to spawn the Node sidecar (binary, args, env, node options).
pub struct DoorConfig {
    /// The Node executable (`node` next to the packaged runtime in
    /// production).
    pub node_program: PathBuf,
    /// Extra node flags before the script path — the production heap
    /// belt (`--max-old-space-size=64`) lives here so every measurement
    /// runs the spawn profile production will use.
    pub node_args: Vec<String>,
    /// The sidecar entry script.
    pub script: PathBuf,
    /// The fake-sidecar behavior selector (test only; empty in
    /// production).
    pub mode: String,
    /// Providers the fake sidecar reports (test only; empty in
    /// production).
    pub providers: Option<Vec<String>>,
    /// Receipt log for the fake sidecar (test only).
    pub log_file: Option<PathBuf>,
    /// Extra environment for the child, on top of the minimal base.
    pub env: Vec<(String, String)>,
    pub spawn_timeout: Duration,
    pub idle_kill: Duration,
    pub drain_max: Duration,
    pub queue_max_wait: Duration,
    pub first_event_timeout: Duration,
    pub inter_event_timeout: Duration,
    pub concurrency: usize,
    pub line_cap: usize,
}

impl DoorConfig {
    fn child_env(&self) -> Vec<(String, String)> {
        let mut env = self.env.clone();
        if !self.mode.is_empty() {
            env.push(("FAKE_MODE".to_owned(), self.mode.clone()));
        }
        if let Some(providers) = &self.providers {
            env.push((
                "FAKE_PROVIDERS".to_owned(),
                serde_json::to_string(providers).unwrap_or_else(|_| "[]".to_owned()),
            ));
        }
        if let Some(log) = &self.log_file {
            env.push(("FAKE_LOG".to_owned(), log.display().to_string()));
        }
        env
    }
}

/// The stderr tail as a suffix, when the child left one.
fn stderr_suffix(detail: &Option<String>) -> String {
    match detail {
        Some(text) => format!(" (stderr: {text})"),
        None => String::new(),
    }
}

/// The refusal a caller reads for a provider the door will not run: an
/// empty name means nothing was chosen yet, a named one that this host
/// cannot serve it - both point at the wizard. The door's own contract is
/// the rule: name what happened, never the internal mechanism.
fn provider_error(provider: &str) -> String {
    if provider.is_empty() {
        "No model is configured for this session yet - run the setup wizard to choose one."
            .to_owned()
    } else {
        format!("This host cannot serve the `{provider}` provider - check the setup wizard.")
    }
}

/// Door-level refusals. The message is the contract where it surfaces
/// to callers: it names what actually happened — never an internal
/// mechanism ("queue", "handshake") that the reader cannot act on.
#[derive(Debug, Clone, thiserror::Error)]
/// Why the door refused or broke.
pub enum DoorError {
    #[error("the model process did not finish starting within {window:?}{}", stderr_suffix(.detail))]
    HandshakeTimeout {
        window: Duration,
        detail: Option<String>,
    },
    #[error("the model process speaks sidecar contract {got}, but this host needs {expected}")]
    ProtocolVersionMismatch { expected: u32, got: u32 },
    #[error("{}", provider_error(.0))]
    ProviderNotAllowed(String),
    #[error("the model process broke the wire contract: {0}")]
    ProtocolViolation(String),
    #[error(
        "the host was already running its maximum number of model calls for the whole {0:?}, so this call never started"
    )]
    QueueTimeout(Duration),
    #[error("the model process accepted the call but sent nothing back")]
    FirstEventTimeout,
    #[error("the model process stopped sending in the middle of the answer")]
    InterEventTimeout,
    #[error("the call was cancelled")]
    Cancelled,
    #[error("the model process exited before the call finished")]
    ProcessExited,
    #[error("the model process could not start: {0}")]
    SpawnFailed(String),
    #[error("the model process link failed: {0}")]
    Io(String),
}

/// The shared interior of the door.
pub(crate) struct DoorInner {
    pub(crate) config: DoorConfig,
    /// The providers the live child announced; refreshed on every spawn.
    pub(crate) providers: Mutex<Vec<String>>,
    pub(crate) state: tokio::sync::watch::Sender<DoorState>,
    /// The live child, when one is up. A killed or crashed child leaves
    /// `None`-worth of work behind: the next call spawns a replacement.
    pub(crate) writes: Mutex<Option<process::ChildWriter>>,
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
            generation: AtomicU64::new(0),
            spawn_lock: Mutex::new(()),
            stderr_tail: Arc::new(std::sync::Mutex::new(String::new())),
            last_exit: std::sync::Mutex::new(None),
            exit_recorded: AtomicBool::new(false),
            routes: Mutex::new(HashMap::new()),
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
        // A new child starts unrecorded: its own death logs once.
        self.inner.exit_recorded.store(false, Ordering::Release);
        let config = self.inner.config.clone();
        let spawned = process::spawn(&config, Arc::clone(&self.inner.stderr_tail)).await;
        let (mut writer, stdout) = match spawned {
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
        *self.inner.writes.lock().await = Some(writer);
        self.inner.last_used_ms.store(now_ms(), Ordering::Relaxed);
        self.inner.state.send_replace(DoorState::Ready);
        {
            let mut fields = serde_json::Map::new();
            fields.insert("generation".to_owned(), serde_json::json!(generation));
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
        if self.state() == DoorState::Draining {
            // A draining child gives up at its own deadline; wait that
            // long instead of starting a second process beside it.
            let cap = self.inner.config.drain_max + Duration::from_millis(250);
            let mut rx = self.inner.state.subscribe();
            let _ = tokio::time::timeout(cap, async {
                while *rx.borrow_and_update() != DoorState::Dead {
                    if rx.changed().await.is_err() {
                        return;
                    }
                }
            })
            .await;
            if self.state() == DoorState::Ready {
                return Ok(());
            }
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

    /// Close stdin and wait for the child; the EOF rule is the portable
    /// orphan guard. A child that ignores EOF is killed after a grace.
    pub async fn shutdown(self) {
        let closed = {
            let mut guard = self.inner.writes.lock().await;
            match guard.as_mut() {
                Some(writes) => {
                    writes.close_stdin();
                    Some(tokio::time::timeout(Duration::from_millis(700), writes.wait()).await)
                }
                None => None,
            }
        };
        if matches!(closed, Some(Err(_))) {
            let mut guard = self.inner.writes.lock().await;
            if let Some(writes) = guard.as_mut() {
                let _ = writes.kill().await;
                let _ = writes.wait().await;
            }
        }
        // The router's EOF marks the door dead; nothing else is needed.
    }

    /// Admission is the only thing that resets the idle clock: events on
    /// a running call are activity, not new work.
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

/// Epoch milliseconds — the daemon-wide reading (`ledger::now_ms`), kept
/// unsigned for the idle-timer atomics.
pub(crate) fn now_ms() -> u64 {
    crate::ledger::now_ms().max(0) as u64
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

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
