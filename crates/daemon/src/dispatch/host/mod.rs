//! The shared record: what one connection carries between requests, and
//! what the daemon reports.
//!
//! `DispatchState` is the per-connection stand-in for a host-wide current
//! controller; `Host` is the authority for what `status` reports (identity,
//! start time, live connection count, shutdown signal) and owns the live
//! services (settings, fanout, executor, runtime view).

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinHandle, JoinSet};

use openbutler_protocol::DaemonStatus;
use openbutler_protocol::ScreenLine;
use openbutler_protocol::entry::UserEntrySource;
use openbutler_protocol::runtime::RuntimeViewData;
use tokio::sync::watch;

use super::fanout::{self, Fanout};

/// The name of the program that is running: the executable's file stem, so a
/// fork or a renamed binary reports its own name instead of a literal. The
/// package name is the fallback when the executable cannot be resolved.
pub fn program_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| env!("CARGO_PKG_NAME").to_owned())
}
use crate::agent::TurnExecutor;
use crate::auth::SignInGate;
use crate::settings::{LoadedSettings, SettingsError, load_settings};

/// The test seam's shape: a replacement spawner takes the path of the
/// program to relaunch.
pub type RestartSpawn = fn(&std::path::Path) -> Result<(), String>;

/// The account scope this connection acts under: the single
/// ownership predicate every session surface reads. Resolved from
/// identity alone — the empty machine account and a `sessions.any`
/// holder are unrestricted; a named account, on any door, reaches
/// only the sessions stamped with its own id. The connection's door
/// (`remote`) never widens or narrows this: a member signed in on
/// the local pipe is still a member, not the machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionScope {
    /// The machine identity (empty user) or a `sessions.any` holder.
    Unrestricted,
    /// A named account, scoped to its own stamped sessions.
    OwnedBy(String),
}

/// The chat this connection has opened. `session.load` records it; the
/// paging and attachment reads address it — the per-connection stand-in for
/// a host-wide current controller (there is no runtime in this build,
/// so the record on disk is the whole truth).
#[derive(Default)]
/// Per-connection dispatch state (current chat, sink, queue flags).
pub struct DispatchState {
    pub(super) current_session: Option<String>,
    /// The client kind the connection attached with; until `attach` sets
    /// it, sends read as terminal (the source's default channel).
    pub(super) client_kind: Option<UserEntrySource>,
    /// This connection's write path, set by the server before dispatch
    /// runs; `attach` subscribes it to the session's fan-out.
    pub(super) sink: Option<fanout::SharedSink>,
    /// The fan-out subscription this connection owns (dropped on a new
    /// attach or when the connection's state is discarded).
    pub(super) subscription: Option<fanout::Subscription>,
    /// Frames an action wants sent *after* its response (the attach
    /// snapshot event rides behind the answer, daemon-host.ts L1459).
    pub(super) pending_events: Vec<Vec<u8>>,
    /// View-only binding: set when the attached chat belongs to a worker
    /// session (arrives with the workers slice); notices stay postable.
    pub read_only: bool,
    /// The workspace this connection is bound to, set by `attach` (and
    /// re-set when `session.load` switches chats, L3633). Every
    /// post-attach action must echo this key (daemon-host.ts L3478).
    pub binding_key: Option<String>,
    /// The action asked the host to stop (the `stop` arm). The connection
    /// performs the request after the response is written: the source
    /// wrote the ack before `setImmediate(requestStop)` (L3211-3212), and
    /// a process that exits first would lose the answer.
    pub(super) shutdown_after_response: bool,
    /// Whether this connection arrived through the remote TCP door. The
    /// server sets it for `Admission::Remote`; identity and process
    /// actions stay on the host machine even for a signed-in session:
    /// the account is the trust boundary for content, never for the
    /// machine credentials.
    pub remote: bool,
    /// This connection's roster handle (server wiring): the id
    /// `register` minted, so a request that restates `clientName` can
    /// fill this entry and the status arm can read the identity back.
    /// `None` on doors that never join the roster (the per-request
    /// HTTP action door).
    pub(super) roster_id: Option<u64>,
    /// This connection's own pace: one token bucket, answered as a
    /// refusal when a stream outpaces the host.
    pub(super) rate: crate::dispatch::rate::RateGate,
    /// Who this connection is for the audit trail: empty on the host
    /// pipe (reads back as `local`), the device session id once a
    /// remote door has admitted it.
    actor: String,
    /// Which account this connection acts for: empty on the host pipe
    /// (no account signed in), the `usr-` id once a remote door
    /// admitted one. Audit evidence and session ownership read it.
    user: String,
    /// Whether this connection IS the machine identity (the host
    /// pipe's operator, or the control plane's credential knock) —
    /// set only by `trust_machine_identity`. Deliberately separate
    /// from `user`: an empty user also arrives via legacy
    /// empty-user session rows, and those must never inherit the
    /// machine's scope or keys by sentinel accident.
    machine_identity: bool,
    /// The role behind this connection's account (`""` on the pipe or
    /// for an unknown account).
    role: String,
    /// The capability keys that role carries: loaded once at admission,
    /// empty until then — the gate denies by default.
    capabilities: BTreeSet<String>,
    /// Test seam for the restart path: `None` (the production state)
    /// spawns the real replacement; a test installs a recorder so no
    /// test process is ever launched from an arm.
    pub restart_spawn: Option<RestartSpawn>,
}

impl DispatchState {
    /// A fresh connection holds no chat yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// The id `session.load` last succeeded with (tests and diagnostics).
    pub fn current_session(&self) -> Option<&str> {
        self.current_session.as_deref()
    }

    /// Hands dispatch the connection's write path (server wiring; tests
    /// pass a recording sink).
    pub fn set_sink(&mut self, sink: fanout::SharedSink) {
        self.sink = Some(sink);
    }

    /// The frames queued behind the current response, drained by the
    /// connection after it writes it.
    pub fn take_pending_events(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.pending_events)
    }

    /// Whether the action that just ran asked for a shutdown; the
    /// connection calls `Host::request_shutdown` once the response is out.
    pub fn take_shutdown_request(&mut self) -> bool {
        let requested = self.shutdown_after_response;
        self.shutdown_after_response = false;
        requested
    }

    /// Who this connection is for the audit trail: `local` on the host
    /// pipe, the device session id on a remote door.
    pub fn actor(&self) -> &str {
        if self.actor.is_empty() {
            "local"
        } else {
            &self.actor
        }
    }

    /// Whether admission minted a session for this connection: the raw
    /// actor field, before [`Self::actor`] reads an empty one back as
    /// `local`. The pipe without a `login` has none; a `login` on any
    /// door does.
    pub fn has_session(&self) -> bool {
        !self.actor.is_empty()
    }

    /// Records the authenticated identity for audit evidence.
    pub fn set_actor(&mut self, actor: impl Into<String>) {
        self.actor = actor.into();
    }

    /// The account behind this connection: `""` on the host pipe, the
    /// `usr-` id once a remote door has admitted one.
    pub fn user(&self) -> &str {
        &self.user
    }

    /// Records the authenticated account for audit evidence and for the
    /// ownership stamp on sessions this connection creates. Naming an
    /// account ends any machine identity: a pipe connection that
    /// signs in stops speaking for the machine from that moment.
    pub fn set_user(&mut self, user: impl Into<String>) {
        self.user = user.into();
        if !self.user.is_empty() {
            self.machine_identity = false;
        }
    }

    /// The capability keys this connection's account holds (empty until
    /// admission loads them; the gate denies by default).
    pub fn allows(&self, key: &str) -> bool {
        self.capabilities.contains(key)
    }

    /// The ownership scope this connection acts under (see
    /// [`SessionScope`]): the one predicate picker, attach, load and
    /// the decision actions all read, so no surface re-derives it
    /// from the door or re-looks-up the account.
    pub fn session_scope(&self) -> SessionScope {
        if self.machine_identity
            || self.allows(openbutler_protocol::Capability::SessionsAny.as_str())
        {
            SessionScope::Unrestricted
        } else {
            SessionScope::OwnedBy(self.user.clone())
        }
    }

    /// Whether this connection is the machine identity itself (no
    /// account signed in) — the host pipe's operator, as opposed to
    /// a named account that signed in through the same door. Set
    /// only by `trust_machine_identity`; an empty `user` alone
    /// (legacy empty-user sessions) never qualifies.
    pub fn is_machine_identity(&self) -> bool {
        self.machine_identity
    }

    /// Records the account's role at admission (empty on the pipe).
    pub fn set_role(&mut self, role: &str) {
        self.role = role.to_owned();
    }

    /// The capability keys this connection holds, sorted — the list the
    /// status answer carries, so a client renders what it may see from the
    /// host instead of guessing from the catalog.
    pub fn capabilities(&self) -> Vec<String> {
        self.capabilities.iter().cloned().collect()
    }

    /// The capability set admission loaded; an empty set denies everything.
    pub fn set_capabilities(&mut self, capabilities: impl IntoIterator<Item = String>) {
        self.capabilities = capabilities.into_iter().collect();
    }

    /// The host pipe's setup: the machine's own identity is the local
    /// admin - the maintenance, configuration and read surface, never
    /// the account surface. The status screen reports exactly these
    /// keys so the operator sees what this connection may do.
    pub fn trust_machine_identity(&mut self) {
        self.machine_identity = true;
        self.set_capabilities(
            openbutler_protocol::Capability::MACHINE_ADMIN
                .iter()
                .map(|key| key.as_str().to_owned()),
        );
    }

    /// The role behind this connection (`""` on the pipe or for an
    /// unknown account).
    pub fn role(&self) -> &str {
        &self.role
    }

    /// Marks the connection as remote (the server, before the first frame).
    pub fn set_remote(&mut self, remote: bool) {
        self.remote = remote;
    }

    /// Records the roster entry this connection registered as (server
    /// wiring, right after `Clients::register`).
    pub fn set_roster_id(&mut self, id: u64) {
        self.roster_id = Some(id);
    }
}

/// What the daemon reports about itself and what keeps it alive.
pub struct Host {
    started_at: String,
    connected_clients: AtomicU32,
    ready: AtomicBool,
    shutdown: watch::Sender<bool>,
    sign_in: SignInGate,
    /// The live settings copy every runtime read goes through. Loaded and
    /// reloaded only by `reload_settings` — one writer for the host.
    settings: RwLock<Option<LoadedSettings>>,
    /// The host-wide turn executor (door + runners). Set once at boot;
    /// `session.send` refuses without it.
    executor: RwLock<Option<Arc<dyn TurnExecutor>>>,
    /// Who receives a session's published events (c3): the roster lives
    /// with the host because a runner publishes across connections.
    fanout: Arc<Fanout>,
    /// The runtime view every published frame carries, per session: a turn in
    /// one chat must never repaint another chat's model, reasoning preference
    /// or workspace. Built when a turn is prepared (`session.send`).
    runtime_views: RwLock<std::collections::HashMap<String, RuntimeViewData>>,
    /// Model picks waiting for their turn boundary
    /// (`session.select-model`): the arm records here, `prepare_send`
    /// reads it for the request, and the runner takes it into the
    /// record when the turn starts. Std mutex — every section is a map
    /// touch, never spanning an await.
    model_picks: std::sync::Mutex<std::collections::HashMap<String, (String, String)>>,
    /// The schedule runner (trigger lifetimes). Set once at boot; the
    /// `schedule.manage` CRUD reloads it and `list` reads its statuses.
    scheduler: RwLock<Option<crate::schedule::ScheduleRunner>>,
    /// The browser surface this process serves, published through
    /// `status` so no client guesses a URL.
    /// The host's own weak handle (set at boot): lets a `&self` method
    /// spawn the schedule pump with an owned `Arc<Host>` — spawned
    /// tasks need `'static`, and dispatch only ever holds `&Host`.
    self_ref: std::sync::OnceLock<std::sync::Weak<Host>>,
    /// Stop counters per lane key (the source's `stopGenerations`):
    /// `session.stop` bumps, the pump captures before each firing and
    /// refuses a turn whose generation moved. Map touch, never an await.
    stop_generations: std::sync::Mutex<std::collections::HashMap<String, u32>>,
    /// The models.dev catalog, set once at boot: usage pricing reads it
    /// (`catalog-estimate`) and later slices serve the pickers from it.
    /// Optional so tests that do not exercise catalog behavior stay
    /// unchanged — without it, usage rows keep `cost_source: none`.
    catalog: std::sync::OnceLock<std::sync::Arc<crate::catalog::CatalogStore>>,
    /// A catalog download is in flight (the click-free "load it" path of
    /// `config.report`). Compare-exchange, so one download per process at a
    /// time and never two threads racing the same generation.
    catalog_warm: Arc<std::sync::atomic::AtomicBool>,
    /// The live connections a host notification reaches (`stop`'s
    /// restart/stop broadcast). Registered by the server per connection;
    /// the requester is always skipped by pointer identity.
    clients: crate::dispatch::clients::Clients,
    connection_tasks: std::sync::Mutex<JoinSet<()>>,
    connection_slots: Arc<Semaphore>,
    http_slots: Arc<Semaphore>,
    http_task: std::sync::Mutex<Option<JoinHandle<()>>>,
    /// Auto-review's short memory: an identical call is reviewed once.
    review_cache: std::sync::Arc<crate::auto_review::cache::Cache>,
    /// The action counters every dispatcher answer is recorded in, and
    /// the `/metrics` scrape reads. Host state: both doors answer through
    /// the dispatcher, so the numbers belong beside the process.
    metrics: crate::metrics::Registry,
    /// The host-wide logger, set once at boot. Before that the host
    /// answers with a discarding logger, so no caller ever branches.
    logger: std::sync::OnceLock<crate::logging::Logger>,
    /// The session-wide pace: one shared bucket per account across
    /// every connection and login it opens (rate.rs), so neither
    /// reconnecting nor re-signing-in resets a per-connection limit.
    session_rate:
        std::sync::Mutex<std::collections::HashMap<String, crate::dispatch::rate::RateGate>>,
}

impl Host {
    /// Identity and clock start now; the shutdown channel opens closed.
    pub fn new() -> Self {
        let started_at = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned());
        let (shutdown, _) = watch::channel(false);
        Self {
            started_at,
            connected_clients: AtomicU32::new(0),
            ready: AtomicBool::new(false),
            shutdown,
            sign_in: SignInGate::new(),
            settings: RwLock::new(None),
            executor: RwLock::new(None),
            fanout: Arc::new(Fanout::new()),
            runtime_views: RwLock::new(std::collections::HashMap::new()),
            model_picks: std::sync::Mutex::new(std::collections::HashMap::new()),
            scheduler: RwLock::new(None),
            self_ref: std::sync::OnceLock::new(),
            stop_generations: std::sync::Mutex::new(std::collections::HashMap::new()),
            catalog: std::sync::OnceLock::new(),
            catalog_warm: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            clients: crate::dispatch::clients::Clients::new(),
            connection_tasks: std::sync::Mutex::new(JoinSet::new()),
            connection_slots: Arc::new(Semaphore::new(256)),
            http_slots: Arc::new(Semaphore::new(64)),
            http_task: std::sync::Mutex::new(None),
            review_cache: std::sync::Arc::new(crate::auto_review::cache::Cache::new()),
            metrics: crate::metrics::Registry::default(),
            logger: std::sync::OnceLock::new(),
            session_rate: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Auto-review's verdict cache (one per process).
    /// The session's shared pace: one bucket per account (falling
    /// back to the actor for keyless machine connections) across
    /// every connection and device session it opens (rate.rs), so
    /// neither reconnecting nor re-signing-in resets the pace. The
    /// account is the budget identity: a fresh device session is a
    /// new actor, and keying on it would hand the same account a
    /// fresh budget per login.
    pub(crate) fn session_admits(&self, state: &DispatchState) -> bool {
        let key = if state.user.is_empty() {
            format!("actor:{}", state.actor())
        } else {
            format!("user:{}", state.user)
        };
        let mut map = self
            .session_rate
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let gate = map
            .entry(key)
            .or_insert_with(crate::dispatch::rate::RateGate::session);
        gate.try_acquire()
    }

    pub fn review_cache(&self) -> &std::sync::Arc<crate::auto_review::cache::Cache> {
        &self.review_cache
    }

    /// The action counters every answer is recorded in; the `/metrics`
    /// scrape renders them.
    pub fn metrics(&self) -> &crate::metrics::Registry {
        &self.metrics
    }

    /// The live-connection roster host notifications walk.
    /// Attaches the host-wide logger (once; the first setter wins).
    pub fn set_logger(&self, logger: crate::logging::Logger) {
        let _ = self.logger.set(logger);
    }

    /// The host's logger — discarding until `set_logger` runs, so events
    /// emitted during boot are never lost to a panic and never require a
    /// `Some` check at every call site.
    pub fn logger(&self) -> crate::logging::Logger {
        self.logger
            .get()
            .cloned()
            .unwrap_or_else(crate::logging::Logger::discarded)
    }

    pub fn clients(&self) -> &crate::dispatch::clients::Clients {
        &self.clients
    }

    pub(crate) fn try_acquire_connection(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.connection_slots).try_acquire_owned().ok()
    }

    pub(crate) fn try_acquire_http_action(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.http_slots).try_acquire_owned().ok()
    }

    pub(crate) fn spawn_connection<F>(&self, future: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.connection_tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .spawn(future);
    }

    pub(crate) fn track_http_task(&self, task: JoinHandle<()>) {
        *self
            .http_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(task);
    }

    pub async fn drain_connections(&self, timeout: Duration) {
        let mut tasks = std::mem::take(
            &mut *self
                .connection_tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        if tokio::time::timeout(timeout, async {
            while tasks.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            tasks.shutdown().await;
        }
    }

    pub async fn drain_http(&self, timeout: Duration) {
        let task = self
            .http_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(mut task) = task
            && tokio::time::timeout(timeout, &mut task).await.is_err()
        {
            task.abort();
            let _ = task.await;
        }
    }

    /// Installs the catalog (boot only; first call wins).
    pub fn set_catalog(&self, catalog: std::sync::Arc<crate::catalog::CatalogStore>) {
        let _ = self.catalog.set(catalog);
    }

    /// The catalog, once boot has installed it.
    pub fn catalog(&self) -> Option<std::sync::Arc<crate::catalog::CatalogStore>> {
        self.catalog.get().cloned()
    }

    /// Starts one background catalog download when nothing is cached and
    /// none is running — the config screen's "load it" path. Returns `true`
    /// while a download is in flight (started now, or already running).
    ///
    /// Dispatch is synchronous, so the download runs on its own thread with
    /// its own current-thread runtime: no connection waits on the network,
    /// and no caller needs a runtime context.
    pub fn warm_catalog(&self) -> bool {
        let Some(catalog) = self.catalog() else {
            return false;
        };
        if catalog.is_loaded() {
            return false;
        }
        if self.catalog_warm.swap(true, Ordering::AcqRel) {
            return true;
        }
        struct SharedReset(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for SharedReset {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let flag = Arc::clone(&self.catalog_warm);
        std::thread::spawn(move || {
            let _reset = SharedReset(flag);
            let built = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let outcome = match built {
                Ok(runtime) => runtime
                    .block_on(
                        catalog
                            .get_index(&crate::catalog::IndexOptions::at(crate::ledger::now_ms())),
                    )
                    .map(|_| ()),
                Err(error) => Err(error.to_string()),
            };
            if let Err(error) = outcome {
                eprintln!("openbutlerd: the provider catalog could not be loaded: {error}");
            }
        });
        true
    }

    /// The live settings copy, if it has been loaded yet. `None` means
    /// nobody called `reload_settings` — the server boot path always does.
    pub fn settings(&self) -> std::sync::RwLockReadGuard<'_, Option<LoadedSettings>> {
        self.settings
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Refresh the live copy from disk under the same lock every reader
    /// uses. A failed load leaves the previous copy untouched: a broken
    /// file must never evict working settings.
    pub fn reload_settings(&self, data_dir: &Path) -> Result<(), SettingsError> {
        let fresh = load_settings(data_dir)?;
        *self
            .settings
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(fresh);
        Ok(())
    }

    /// The shared sign-in lock: every remote connection counts its failures
    /// here, so five wrong passwords from any number of sockets hold the door
    /// for a minute. In memory, so a host restart clears it.
    pub fn sign_in(&self) -> &SignInGate {
        &self.sign_in
    }

    /// Queues a model pick for the session's next turn boundary
    /// (`session.select-model` — accepted while a run is going; it
    /// never lands under the running request).
    pub fn queue_model_pick(&self, session_id: &str, provider_id: String, model_id: String) {
        self.model_picks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session_id.to_owned(), (provider_id, model_id));
    }

    /// The pick waiting for the session's next turn, if any. Read by
    /// `prepare_send`, which must not consume it — the runner takes it
    /// at the boundary.
    pub fn peek_model_pick(&self, session_id: &str) -> Option<(String, String)> {
        self.model_picks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned()
    }

    /// Consumes the pick exactly once, at the turn boundary (legacy
    /// `selectModel` adopting the session's state).
    pub fn take_model_pick(&self, session_id: &str) -> Option<(String, String)> {
        self.model_picks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id)
    }

    /// The event roster runners publish to.
    pub fn fanout(&self) -> &Fanout {
        self.fanout.as_ref()
    }

    pub(crate) fn fanout_handle(&self) -> Arc<Fanout> {
        Arc::clone(&self.fanout)
    }

    /// This session's runtime view, if a turn was prepared for it already.
    pub fn runtime_view(&self, session_id: &str) -> Option<RuntimeViewData> {
        self.runtime_views
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned()
    }

    /// Sets the runtime view a prepared turn publishes with (built from
    /// the settings `session.send` resolved). Keyed by session: two chats open
    /// at once each carry their own model and reasoning preference.
    pub fn set_runtime_view(&self, session_id: &str, view: RuntimeViewData) {
        self.runtime_views
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session_id.to_owned(), view);
    }

    /// Install the turn executor (boot wiring or a test double).
    pub fn set_executor(&self, executor: Arc<dyn TurnExecutor>) {
        *self
            .executor
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(executor);
    }

    /// Points the host at its own `Arc` (boot wiring): the handle the
    /// pump spawn upgrades.
    pub fn set_self_ref(&self, host: &Arc<Host>) {
        let _ = self.self_ref.set(Arc::downgrade(host));
    }

    /// The source's `stopGenerations.set(key, (get ?? 0) + 1)` — a stop
    /// without `keepQueue` moves the lane's generation so a firing
    /// captured before it refuses to run.
    pub fn bump_stop_generation(&self, lane_key: &str) {
        let mut map = self
            .stop_generations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *map.entry(lane_key.to_owned()).or_insert(0) += 1;
    }

    /// The current generation counter for a lane (missing = 0).
    pub fn stop_generation(&self, lane_key: &str) -> u32 {
        self.stop_generations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(lane_key)
            .copied()
            .unwrap_or(0)
    }

    /// Runs one schedule-pump pass on the runtime (the source's
    /// `pumpEvents` at startup and after every queued event). Safe to
    /// call before `set_self_ref`: without the handle it does nothing.
    /// The caller hands over its data directory: the pump must never guess
    /// a global path, or a test that triggers a mutation would fire the
    /// schedules in the owner's real store.
    pub fn spawn_schedule_pump(&self, data_dir: &Path) {
        let Some(host) = self.self_ref.get().and_then(std::sync::Weak::upgrade) else {
            return;
        };
        let Some(runtime) = tokio::runtime::Handle::try_current().ok() else {
            return;
        };
        let data_dir = data_dir.to_path_buf();
        runtime.spawn(async move {
            if let Err(error) = crate::schedule::pump::pump_once(&host, &data_dir).await {
                eprintln!("openbutlerd: schedule pump: {error}");
            }
        });
    }

    /// The installed executor, if any.
    pub fn executor(&self) -> Option<Arc<dyn TurnExecutor>> {
        self.executor
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Install the schedule runner (boot wiring or a test).
    pub fn set_scheduler(&self, scheduler: crate::schedule::ScheduleRunner) {
        *self
            .scheduler
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(scheduler);
    }

    /// The installed runner (the CRUD reloads it, `list` reads its
    /// statuses). `None` before boot wiring: adapter states then read
    /// `idle`, which is the source's fallback for an unknown id.
    pub fn scheduler(
        &self,
    ) -> std::sync::RwLockReadGuard<'_, Option<crate::schedule::ScheduleRunner>> {
        self.scheduler
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The current status view (`status` action): the host-owned rows of
    /// the status screen. The program and its doors, then the process and
    /// its start stamp — facts only the host knows. The status arm appends
    /// the connection-scoped rows (session, attached clients).
    pub fn status(&self) -> DaemonStatus {
        let connected_clients = self.connected_clients.load(Ordering::SeqCst);
        let version = env!("CARGO_PKG_VERSION");
        // The doors this host listens on: the pipe always, the configured
        // remote address when one is saved, and the control plane port.
        let mut doors = vec!["pipe".to_owned()];
        if let Some(listen) = self.listen_address() {
            doors.push(listen);
        }
        doors.push(format!(
            "plane {}",
            openbutler_protocol::DEFAULT_CONTROL_PLANE_PORT
        ));
        let host_row = format!(
            "{} {version} \u{2014} listening on {}",
            program_name(),
            doors.join(", ")
        );
        // The start stamp at second precision: the screen never shows
        // sub-second noise, and the trailing `Z` stays.
        let since = match self.started_at.split_once('.') {
            Some((head, tail)) if tail.ends_with('Z') => format!("{head}Z"),
            _ => self.started_at.clone(),
        };
        let state_row = format!(
            "running \u{2014} pid {}, since {}",
            std::process::id(),
            since
        );
        // The agent computer state, computed here: the setting plus
        // whether the control plane answers right now. Off needs no
        // probe; on without a plane says so instead of implying health.
        let agent_on = self
            .settings()
            .as_ref()
            .and_then(|loaded| loaded.store.daemon.as_ref())
            .and_then(|daemon| daemon.agent_sandbox)
            .unwrap_or(false);
        let agent_row = if agent_on {
            match crate::sandbox::lifecycle::plane_reachable() {
                Ok(()) => "on",
                Err(_) => "on (control plane not reachable)",
            }
        } else {
            "off"
        };
        let lines = vec![
            ScreenLine::plain(format!("{:<10} {}", "host:", host_row)),
            ScreenLine::plain(format!("{:<10} {}", "state:", state_row)),
            ScreenLine::plain(format!("{:<10} {}", "agent computer:", agent_row)),
        ];
        DaemonStatus {
            pid: std::process::id(),
            started_at: self.started_at.clone(),
            connected_clients,
            schedules: None,
            unresponsive: None,
            entry: None,
            // The build identity is informational: the client's own version is
            // its own, and compatibility is decided by the protocol version on
            // the wire, never by comparing these strings.
            build_id: Some(Some(version.to_owned())),
            // Host is machine-wide and cannot know a connection's capability
            // keys; the dispatch status arm injects them (connection-scoped).
            capabilities: Vec::new(),
            lines,
        }
    }

    /// The saved remote-listener preference, when one is configured — the
    /// `host:` row's address door. `None` before `reload_settings` ran or
    /// when no listener is saved.
    fn listen_address(&self) -> Option<String> {
        let live = self.settings();
        live.as_ref()
            .and_then(|loaded| loaded.store.daemon.as_ref())
            .and_then(|daemon| daemon.listen.clone())
            .filter(|text| !text.is_empty())
    }

    /// Live IPC connections are counted by RAII guards in the server.
    pub(crate) fn client_enter(&self) {
        self.connected_clients.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn client_exit(&self) {
        self.connected_clients.fetch_sub(1, Ordering::SeqCst);
    }

    /// Subscribe to the shutdown signal (serve loop + tests).
    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }

    pub fn mark_ready(&self) {
        self.ready.store(true, Ordering::SeqCst);
    }

    /// Ask the serve loop to stop; idempotent.
    pub fn request_shutdown(&self) {
        self.ready.store(false, Ordering::SeqCst);
        let _ = self.shutdown.send(true);
    }
}

impl Default for Host {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{DispatchState, Host, program_name};

    #[test]
    fn the_program_name_is_the_running_executable() {
        let exe = match std::env::current_exe() {
            Ok(path) => path,
            Err(error) => panic!("current exe: {error}"),
        };
        let stem = match exe.file_stem() {
            Some(stem) => stem.to_string_lossy().into_owned(),
            None => panic!("the executable has a file stem"),
        };
        assert_eq!(program_name(), stem);
    }

    /// Regression (security hunt): the session-wide pace is keyed by
    /// account now, not by device session — exhausting one login's
    /// budget must not be reset by minting a fresh session for the
    /// same account.
    #[test]
    fn a_fresh_login_does_not_reset_the_accounts_pace() {
        let host = Host::new();
        let mut first = DispatchState::new();
        first.set_actor("ses-FIRST00001");
        first.set_user("usr-MEMBER001");
        let mut admitted = 0usize;
        for _ in 0..200 {
            if host.session_admits(&first) {
                admitted += 1;
            }
        }
        assert!(admitted >= 100, "the burst is served: {admitted}");
        assert!(!host.session_admits(&first), "the burst is spent");

        let mut second = DispatchState::new();
        second.set_actor("ses-SECOND0001");
        second.set_user("usr-MEMBER001");
        assert!(
            !host.session_admits(&second),
            "a fresh device session inherits the spent account budget"
        );

        let mut other = DispatchState::new();
        other.set_actor("ses-OTHER00001");
        other.set_user("usr-MEMBER002");
        assert!(
            host.session_admits(&other),
            "a different account keeps its own budget"
        );
    }
}
