//! OpenButler background host entry point.
//!
//! `openbutlerd run` serves the IPC endpoint until `stop` or Ctrl+C;
//! any other invocation prints the protocol version.

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use openbutler_daemon::agent::door::DoorExecutor;
use openbutler_daemon::sidecar::DoorConfig;
use openbutler_daemon::{config, dispatch::Host, server};

fn main() -> ExitCode {
    openbutler_daemon::keys::init_native_store();
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("run") => run(&mut args),
        Some("supervise") => supervise(),
        Some("executor") => executor(&mut args),
        // The apply helper: a staged copy of this binary executing one
        // journaled product update while no host serves.
        Some("update-apply") => update_apply(&mut args),
        _ => {
            println!(
                "openbutlerd {} (daemon) protocol v{}",
                env!("CARGO_PKG_VERSION"),
                openbutler_protocol::DAEMON_PROTOCOL_VERSION
            );
            ExitCode::SUCCESS
        }
    }
}

/// `openbutlerd executor` — retired with the executor separation
/// (2026-12-12): the origin serve runs as the standalone
/// `openbutler-executor` binary from the openbutler-executor
/// repository, a tool-independent runner bridge. The mode stays
/// recognized so old scripts and the CLI's legacy fallback get the
/// migration sentence instead of an unknown-mode surprise.
fn executor(_args: &mut std::iter::Skip<std::env::Args>) -> ExitCode {
    eprintln!(
        "The origin executor now runs as the standalone openbutler-executor binary. \
         Install it through your client installer, then start it with openbutler executor start."
    );
    ExitCode::FAILURE
}

/// `update-apply --journal <path>`: the staged helper copy runs the
/// journaled transaction (wait lock-free, swap, health-check, commit or
/// roll back whole). Never serves.
fn update_apply(args: &mut std::iter::Skip<std::env::Args>) -> ExitCode {
    let rest: Vec<String> = args.collect();
    match openbutler_daemon::update::run_helper(&rest) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            let logger = openbutler_daemon::logging::Logger::for_data_dir(&config::data_dir());
            logger.error(
                "host.log",
                serde_json::json!({"message": format!("update-apply: {message}")})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
            ExitCode::FAILURE
        }
    }
}

/// `supervise`: the control plane - status, start, stop, restart for the
/// host, through an API that outlives every stop.
fn supervise() -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("openbutlerd: could not start the supervisor runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async {
        match openbutler_daemon::supervisor::serve(config::data_dir()).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("openbutlerd: {message}");
                ExitCode::FAILURE
            }
        }
    })
}

/// `run [--listen <addr:port>]`: serve the local IPC endpoint and, when an
/// address is configured, the remote TCP listener behind the admission gate.
fn run(args: &mut impl Iterator<Item = String>) -> ExitCode {
    let mut listen: Option<String> = None;
    let mut no_listen = false;
    let mut handover = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            // The update swap and the warm restart spawn this mode: the
            // live host is leaving the lock on purpose, so the contender
            // waits out its shutdown instead of refusing.
            "--handover" => handover = true,
            "--listen" => match args.next() {
                Some(addr) => listen = Some(addr),
                None => {
                    eprintln!("openbutlerd: --listen needs an address, e.g. 127.0.0.1:8317");
                    return ExitCode::FAILURE;
                }
            },
            "--no-listen" => no_listen = true,
            other => {
                eprintln!("openbutlerd: unknown run option `{other}`");
                return ExitCode::FAILURE;
            }
        }
    }

    // One rule for the flag and for a saved `daemon.listen`: the parse
    // runs after the settings load below, because a saved target is the
    // value `daemonRunOptions` would have spawned with.

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("openbutlerd: could not start the async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async {
        // Source order (`runDaemonProcess`): the entry lock first, then
        // the host's own answer, before anything is built. The binding
        // lives to the end of this block, so every path out — failure,
        // refusal, or a clean stop — releases it through `Drop`.
        let acquisition = if handover {
            openbutler_daemon::start_lock::acquire_handover(&config::data_dir()).await
        } else {
            openbutler_daemon::start_lock::acquire(&config::data_dir()).await
        };
        let _start_lock = match acquisition {
            Ok(lock) => lock,
            Err(message) => {
                eprintln!("openbutlerd: {message}");
                return ExitCode::FAILURE;
            }
        };
        // The host's own structured log: one JSON record per line inside
        // the data directory, redacted and rotated by the logging module.
        let logger = openbutler_daemon::logging::Logger::for_data_dir(&config::data_dir());
        // An update interrupted mid-apply settles here, before anything
        // serves: backups restore whole, then the normal boot continues.
        openbutler_daemon::update::recover_on_startup(&config::data_dir());
        {
            let mut fields = serde_json::Map::new();
            fields.insert("pid".to_owned(), serde_json::json!(std::process::id()));
            logger.info("host.started", fields);
        }
        if let Some(pid) = openbutler_daemon::start_lock::host_pid(&config::data_dir()).await {
            logger.error(
                "host.log",
                serde_json::json!({"message": format!("An Openbutler host is already running (pid {pid}).")}).as_object().cloned().unwrap_or_default(),
            );
            logger.flush();
            return ExitCode::FAILURE;
        }
        // Every host provisions its own supervisor on first boot, so no
        // operator runs an extra command: idempotent, standard-install
        // only, and a registration failure is reported - never fatal,
        // because the host runs either way.
        if openbutler_daemon::autostart::should_auto_supervise(std::env::var_os(
            "OPENBUTLER_DATA_DIR",
        )) && let Ok(exe) = std::env::current_exe()
            && !openbutler_daemon::autostart::installed(&exe)
        {
            let entry = openbutler_daemon::autostart::Entry::new(exe);
            if let Err(error) = openbutler_daemon::autostart::install(&entry) {
                logger.warn(
                    "host.log",
                    serde_json::json!({"message": format!("start-at-sign-in was not registered: {error}")}).as_object().cloned().unwrap_or_default(),
                );
            }
        }
        // The host is up: any earlier operator stop no longer applies -
        // starting is itself the decision to run again.
        if let Err(error) = openbutler_daemon::supervisor::clear_user_stopped(&config::data_dir()) {
            logger.warn(
                "host.log",
                serde_json::json!({"message": error.to_string()}).as_object().cloned().unwrap_or_default(),
            );
        }
        // An armed backup restore swaps the data directory before
        // anything reads it (settings reload below must see the
        // restored state). A failed completion refuses the boot
        // rather than serving a half-swapped directory as truth.
        match openbutler_daemon::backup::perform_pending_restore(&config::data_dir()) {
            Ok(openbutler_daemon::backup::RestoreOutcome::Restored { pre_restore }) => {
                logger.info(
                    "host.log",
                    serde_json::json!({"message": format!("backup restore completed; previous state kept at {}", pre_restore.display())}).as_object().cloned().unwrap_or_default(),
                );
            }
            Ok(openbutler_daemon::backup::RestoreOutcome::Aborted) => {
                logger.warn(
                    "host.log",
                    serde_json::json!({"message": "pending backup restore aborted before the swap; previous state kept"}).as_object().cloned().unwrap_or_default(),
                );
            }
            Ok(openbutler_daemon::backup::RestoreOutcome::None) => {}
            Err(error) => {
                logger.error(
                    "host.backup_restore_failed",
                    serde_json::json!({"error": error.to_string()}).as_object().cloned().unwrap_or_default(),
                );
                logger.flush();
                return ExitCode::FAILURE;
            }
        }
        openbutler_daemon::backup::cleanup_staging(&config::data_dir());
        let host = Arc::new(Host::new());
        // The host-wide log: every subsystem reaches it through
        // `host.logger()`; this process keeps its own clone for the
        // lifecycle lines that precede the host.
        host.set_logger(logger.clone());
        // Boot validates and loads the live settings copy; a broken store
        // refuses to start rather than running on defaults.
        if let Err(error) = host.reload_settings(&config::data_dir()) {
            logger.error(
                "host.migration_failed",
                serde_json::json!({"what": "settings-reload", "error": error.to_string()}).as_object().cloned().unwrap_or_default(),
            );
            logger.flush();
            return ExitCode::FAILURE;
        }
        // Keys leave the filesystem: the one-time import walks the file
        // document at every boot until it is empty (idempotent,
        // crash-safe). A failure degrades the run - the file keeps its
        // entries and the next boot retries - it never refuses to start.
        if let Err(error) = openbutler_daemon::keys::migrate_file_secrets(&config::data_dir()) {
            logger.error(
                "host.migration_failed",
                serde_json::json!({"what": "key-migration", "error": error.to_string()}).as_object().cloned().unwrap_or_default(),
            );
        }
        // Legacy global MCP definitions become the single admin
        // account's per-account file (or drop): one-time, idempotent.
        // A failure is reported, never fatal - the next boot retries.
        match openbutler_daemon::settings::mcp::migrate_global_mcp(&config::data_dir()) {
            Ok(Some(sentence)) => logger.info(
                "host.log",
                serde_json::json!({"message": sentence}).as_object().cloned().unwrap_or_default(),
            ),
            Ok(None) => {}
            Err(error) => logger.error(
                "host.migration_failed",
                serde_json::json!({"what": "mcp-migration", "error": error.to_string()}).as_object().cloned().unwrap_or_default(),
            ),
        }
        // (The install-shape marker is retired: installs are identical
        // and capabilities are probed live, never recorded.)
        // Agent computer upgrade + heal: installs that predate the
        // setting and already carry sandbox trees keep the feature on
        // (persisted once); with the feature on, every account's
        // container exists and runs from boot. Failures are reported,
        // never fatal - the host runs either way.
        match openbutler_daemon::sandbox::lifecycle::migrate_agent_sandbox_setting(
            &config::data_dir(),
        ) {
            Ok(true) => {
                logger.info(
                    "host.log",
                    serde_json::json!({"message": "agent computer setting migrated on (existing sandboxes found)"}).as_object().cloned().unwrap_or_default(),
                );
                if let Err(error) = host.reload_settings(&config::data_dir()) {
                    logger.error(
                        "host.migration_failed",
                        serde_json::json!({"what": "agent-sandbox-settings-reload", "error": error.to_string()}).as_object().cloned().unwrap_or_default(),
                    );
                    logger.flush();
                    return ExitCode::FAILURE;
                }
            }
            Ok(false) => {}
            Err(error) => {
                logger.error(
                    "host.migration_failed",
                    serde_json::json!({"what": "agent-sandbox-setting", "error": error.to_string()}).as_object().cloned().unwrap_or_default(),
                );
            }
        }
        for (account_id, result) in
            openbutler_daemon::sandbox::lifecycle::heal_agent_computers(&config::data_dir(), &logger)
        {
            if let Err(error) = result {
                logger.error(
                    "sandbox.heal_failed",
                    serde_json::json!({"account": account_id, "error": error.to_string()}).as_object().cloned().unwrap_or_default(),
                );
            }
        }
        // The listener: the flag wins, `--no-listen` suppresses the saved
        // preference, and otherwise `settings.daemon.listen` applies — the
        // value the CLI's `--listen` persisted for every later boot
        // (source: `daemonRunOptions`). Parsed here so a saved target is
        // held to the same rule as a typed one.
        let saved_listen = {
            let live = host.settings();
            live.as_ref()
                .and_then(|loaded| loaded.store.daemon.as_ref())
                .and_then(|daemon| daemon.listen.as_deref())
                .map(str::to_owned)
        };
        let listen = match openbutler_daemon::listen_target::effective_listen(
            listen.as_deref(),
            no_listen,
            saved_listen.as_deref(),
        ) {
            Some(spec) => match openbutler_daemon::listen_target::parse_listen_target(&spec) {
                Ok(target) => Some(format!("{}:{}", target.host, target.port)),
                Err(error) => {
                    logger.error(
                        "host.listen_failed",
                        serde_json::json!({"error": error.to_string()}).as_object().cloned().unwrap_or_default(),
                    );
                    logger.flush();
                    return ExitCode::FAILURE;
                }
            },
            None => None,
        };
        // The models.dev catalog: one store per data dir over the real
        // HTTP transport; the fetch runs lazily on the first price read
        // (usage accounting), so boot never waits on the network.
        host.set_catalog(Arc::new(
            openbutler_daemon::catalog::CatalogStore::with_transport(
                &config::data_dir(),
                Arc::new(openbutler_daemon::catalog::HttpTransport),
            ),
        ));
        // The turn executor is host-wide: one door (spawned on the first
        // send — an idle daemon never pays for the sidecar), one runner
        // per session.
        host.set_executor(Arc::new(DoorExecutor::new(
            config::data_dir(),
            production_door_config(),
            Arc::downgrade(&host),
        )));
        host.set_self_ref(&host);
        // The schedule runner: one host writer, publishes straight into
        // the feed, boot-reloads every stored trigger. Interrupted rows
        // recover first — the one-shot priors read clean state.
        let mut schedule_writer =
            match openbutler_daemon::ledger::LedgerWriter::open(&config::data_dir()) {
                Ok(writer) => writer,
                Err(error) => {
                    logger.error(
                        "ledger.open_failed",
                        serde_json::json!({"what": "schedule-writer", "error": error.to_string()}).as_object().cloned().unwrap_or_default(),
                    );
                    logger.flush();
                    return ExitCode::FAILURE;
                }
            };
        if let Err(error) = schedule_writer.recover_interrupted_actions() {
            logger.error(
                "ledger.write_failed",
                serde_json::json!({"what": "recover-interrupted-actions", "error": error.to_string()}).as_object().cloned().unwrap_or_default(),
            );
            logger.flush();
            return ExitCode::FAILURE;
        }
        if let Err(error) = schedule_writer.recover_interrupted_events() {
            logger.error(
                "ledger.write_failed",
                serde_json::json!({"what": "recover-interrupted-events", "error": error.to_string()}).as_object().cloned().unwrap_or_default(),
            );
            logger.flush();
            return ExitCode::FAILURE;
        }
        let schedule_writer = Arc::new(std::sync::Mutex::new(schedule_writer));
        let publish_writer = Arc::clone(&schedule_writer);
        let runner = openbutler_daemon::schedule::ScheduleRunner::new(
            Arc::clone(&schedule_writer),
            Arc::new(move |event| {
                publish_writer
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert_event(&event)
                    .map(|_inserted| ())
                    .map_err(|error| error.to_string())
            }),
            {
                let runner_logger = logger.clone();
                Arc::new(move |message: String| {
                    runner_logger.warn(
                        "host.log",
                        serde_json::json!({"message": message}).as_object().cloned().unwrap_or_default(),
                    )
                })
            },
        );
        let stored_schedules = match openbutler_daemon::state::schedules::load(&config::data_dir())
        {
            Ok(schedules) => schedules,
            Err(error) => {
                logger.error(
                    "host.log",
                    serde_json::json!({"message": error.to_string()}).as_object().cloned().unwrap_or_default(),
                );
                logger.flush();
                return ExitCode::FAILURE;
            }
        };
        runner.reload(stored_schedules);
        host.set_scheduler(runner);
        // A pending schedule event from a previous run fires at boot —
        // the source pumps at startup too (recovered interrupted rows
        // are already final, so only `pending` is left to consume).
        // Placed after the host writer: both open the same schema, and
        // racing it deadlocks the first pump pass on Windows
        // (`database is locked`).
        host.spawn_schedule_pump(&config::data_dir());
        // The automatic snapshot loop: same due-check cadence as the
        // supervisor's health pass, snapshots through the manual path.
        tokio::spawn(openbutler_daemon::backup::schedule_loop(
            config::data_dir(),
        ));
        // The patch-update check retrieves in the background (jittered
        // first pass, then daily); the swap waits for the operator's
        // `openbutler update`, never for this loop.
        openbutler_daemon::update::spawn(config::data_dir(), logger.clone());
        let shutdown = host.subscribe_shutdown();

        if let Some(addr) = listen {
            let bound = server::http::serve_ws(
                &addr,
                host.clone(),
                config::data_dir(),
                openbutler_daemon::auth::REMOTE_AUTH_TIMEOUT,
            )
            .await;
            match bound {
                Ok(bound) => {
                    let mut fields = serde_json::Map::new();
                    fields.insert(
                        "message".to_owned(),
                        serde_json::json!(format!("remote listener: {bound}")),
                    );
                    logger.info("host.log", fields);
                }
                Err(error @ server::socket::ListenError::NoAccount) => {
                    // The host keeps running, local only: the door stays shut
                    // and the machine log carries the reason.
                    let message = format!("remote listener not opened on {addr}: {error}");
                    let mut fields = serde_json::Map::new();
                    fields.insert("message".to_owned(), serde_json::json!(message));
                    logger.warn("host.listen_refused", fields);
                }
                Err(error) => {
                    logger.error(
                        "host.listen_failed",
                        serde_json::json!({"error": error.to_string()}).as_object().cloned().unwrap_or_default(),
                    );
                    logger.flush();
                    return ExitCode::FAILURE;
                }
            }
        }

        let endpoint = server::socket::endpoint_for(&config::data_dir());
        let served = server::socket::serve(endpoint, host.clone(), shutdown);

        let code = tokio::select! {
            result = served => match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    logger.error(
                        "host.listen_failed",
                        serde_json::json!({"what": "ipc-serve", "error": error.to_string()}).as_object().cloned().unwrap_or_default(),
                    );
                    logger.flush();
                    ExitCode::FAILURE
                }
            },
            () = openbutler_daemon::shutdown::shutdown_signal() => {
                host.request_shutdown();
                ExitCode::SUCCESS
            }
        };
        host.request_shutdown();
        if let Some(executor) = host.executor() {
            executor.stop_all();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while executor.busy_count() > 0 && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            executor.shutdown().await;
        }
        let scheduler_shutdown = {
            let scheduler = host.scheduler();
            scheduler.as_ref().map(|runner| runner.shutdown())
        };
        if let Some(Err(error)) = scheduler_shutdown {
            logger.error(
                "host.log",
                serde_json::json!({"message": format!("scheduler shutdown failed: {error}")}).as_object().cloned().unwrap_or_default(),
            );
        }
        host.drain_http(Duration::from_secs(1)).await;
        host.drain_connections(Duration::from_secs(1)).await;
        logger.info("host.stopped", serde_json::Map::new());
        // Drain the writer queue before the process ends: the last
        // records must be on disk, not in the channel.
        logger.flush();
        // An armed restore swaps now, with the host fully down; the
        // supervisor's health pass brings the host back on the
        // restored state (or the operator restarts it by hand).
        match openbutler_daemon::backup::execute_armed_restore(&config::data_dir()) {
            Ok(Some(pre_restore)) => {
                logger.info(
                    "host.log",
                    serde_json::json!({"message": format!("backup restore swapped in; previous state kept at {}", pre_restore.display())}).as_object().cloned().unwrap_or_default(),
                );
            }
            Ok(None) => {}
            Err(error) => {
                logger.error(
                    "host.backup_restore_failed",
                    serde_json::json!({"error": error.to_string()}).as_object().cloned().unwrap_or_default(),
                );
            }
        }
        code
    })
}

/// The sidecar door for a production boot. `OPENBUTLER_NODE` and
/// `OPENBUTLER_SIDECAR` override both paths (development); otherwise the
/// packaged layout sits beside the binary and the workspace copy is the
/// last resort. The heap belt keeps the node process's commit bounded —
/// every measurement already runs this profile.
fn production_door_config() -> DoorConfig {
    let node_program = config::node_program();
    let script = std::env::var_os("OPENBUTLER_SIDECAR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            let beside = std::env::current_exe().ok().and_then(|exe| {
                exe.parent()
                    .map(|dir| dir.join("sidecar").join("dist").join("entry.js"))
            });
            match beside {
                Some(path) if path.exists() => path,
                _ => workspace_sidecar_script(),
            }
        });
    DoorConfig {
        node_program,
        node_args: vec!["--max-old-space-size=64".to_owned()],
        script,
        mode: String::new(),
        providers: None,
        log_file: None,
        env: Vec::new(),
        spawn_timeout: Duration::from_secs(15),
        // The M2 memory decision: no sidecar sits idle longer than this.
        idle_kill: Duration::from_secs(600),
        queue_max_wait: Duration::from_millis(2500),
        // Silence windows, not duration caps: any routed event
        // (text, reasoning, tool, usage) resets both, so long
        // provider-side thinking that streams nothing is bounded
        // only after 15 quiet minutes, and a steadily streaming
        // call never trips them however long it runs.
        first_event_timeout: Duration::from_secs(900),
        inter_event_timeout: Duration::from_secs(900),
        concurrency: 4,
        line_cap: 64 * 1024,
    }
}

/// The workspace copy of the sidecar entry, for a boot without a packaged
/// layout beside the binary (a local build, a test run). The daemon manifest
/// lives in `crates/daemon`, so the workspace crate root is two levels up -
/// the previous single `..` resolved to `crates/sidecar`, which does not
/// exist, and every boot without the packaged layout died at spawn with
/// `MODULE_NOT_FOUND`.
fn workspace_sidecar_script() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("sidecar")
        .join("src")
        .join("entry.mjs")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fail-before: with the single `..` the answer was
    /// `<manifest>/../sidecar/src/entry.mjs` (`crates/sidecar`), which does
    /// not exist, so a boot without the packaged layout spawned nothing.
    #[test]
    fn the_workspace_sidecar_fallback_reaches_the_script() {
        let script = workspace_sidecar_script();
        assert!(
            script.exists(),
            "the workspace sidecar entry must exist: {}",
            script.display()
        );
    }
}
