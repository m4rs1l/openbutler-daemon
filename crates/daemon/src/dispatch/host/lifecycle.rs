use super::*;

impl Host {
    /// Auto-review's verdict cache (one per process).
    /// The session's shared pace: one bucket per account (falling
    /// back to the actor for keyless machine connections) across
    /// every connection and device session it opens (rate.rs), so
    /// neither reconnecting nor re-signing-in resets the pace. The
    /// account is the budget identity: a fresh device session is a
    /// new actor, and keying on it would hand the same account a
    /// fresh budget per login.
    pub(crate) fn session_admits(&self, state: &DispatchState) -> bool {
        let key = if state.user().is_empty() {
            format!("actor:{}", state.actor())
        } else {
            format!("user:{}", state.user())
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
        let mut lines = vec![
            ScreenLine::plain(format!("{:<10} {}", "host:", host_row)),
            ScreenLine::plain(format!("{:<10} {}", "state:", state_row)),
            ScreenLine::plain(format!("{:<10} {}", "agent computer:", agent_row)),
        ];
        // A credential store that never registered is a degraded
        // host, said here at startup visibility rather than at the
        // first failed turn.
        if !crate::keys::credential_store_available() {
            lines.push(ScreenLine::plain(format!(
                "{:<10} {}",
                "credentials:",
                "unavailable \u{2014} provider keys cannot be read (see startup log)"
            )));
        }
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
