//! The apply helper: a copy of the currently running daemon binary, staged
//! beside the update and spawned detached. It waits for this host to exit
//! (the start lock frees), then executes the journaled transaction:
//! stop the executor, swap executor → cli → daemon, start the new daemon,
//! health-check it, start the executor, health-check it — or restore the
//! whole previous set and restart it. The helper runs from staging, so it
//! is never the file being replaced.

use std::path::{Path, PathBuf};
use std::time::Duration;

use openbutler_update::Lifecycle;
use openbutler_update::journal::Journal;
use openbutler_update::plan::UpdatePlan;
use openbutler_update::transaction::{
    ApplyOutcome, ComponentDestinations, StagedSet, execute, journal_for, recover,
};

use super::ProductInstall;
use super::check::staged_from_marker;

/// Everything the synchronized update command hands the helper.
pub(crate) struct PreparedApply {
    pub(crate) journal_path: PathBuf,
    pub(crate) helper_path: PathBuf,
}

/// Writes the verified journal and stages the helper copy of this binary.
pub(crate) fn prepare_apply(
    data_dir: &Path,
    install: &ProductInstall,
    version: &str,
) -> Result<PreparedApply, String> {
    let updates_root = data_dir.join("updates");
    let (staged, components) = staged_from_marker(&updates_root, version)
        .ok_or_else(|| format!("no staged update for {version}"))?;
    let plan = plan_from_journal_inputs(version, &staged, components);
    let destinations = destinations_for(install)?;
    let exe = std::env::current_exe()
        .map_err(|error| format!("could not locate the running build: {error}"))?;
    let transaction_id = format!("{}-{}", version, std::process::id());
    let mut journal = journal_for(
        &plan,
        &install.product_version,
        transaction_id,
        &staged,
        &destinations,
    );
    let journal_path = updates_root.join("journal.json");
    journal
        .save(&journal_path)
        .map_err(|error| error.to_string())?;

    let version_dir = openbutler_update::version_staging_dir(&updates_root, version);
    let helper_dir = version_dir.join("helper");
    std::fs::create_dir_all(&helper_dir).map_err(|error| format!("staging directory: {error}"))?;
    let helper_name = exe
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_else(|| "openbutlerd".into());
    let helper_path = helper_dir.join(helper_name);
    std::fs::copy(&exe, &helper_path)
        .map_err(|error| format!("could not stage the apply helper: {error}"))?;
    openbutler_update::make_executable(&helper_path)?;
    let _ = &mut journal;
    Ok(PreparedApply {
        journal_path,
        helper_path,
    })
}

fn plan_from_journal_inputs(
    version: &str,
    staged: &StagedSet,
    components: openbutler_update::Components,
) -> UpdatePlan {
    // The journal only needs the plan's version, component versions and
    // target; the artifacts were verified at staging time and the staged
    // paths ride in the journal itself. The marker proved all three.
    UpdatePlan {
        version: version.to_owned(),
        components,
        target: staged.target.clone(),
        target_entry: openbutler_update::Target {
            install: dummy_asset(),
            update: openbutler_update::UpdateAssets {
                daemon: dummy_asset(),
                cli: dummy_asset(),
                executor: dummy_asset(),
            },
        },
    }
}

fn dummy_asset() -> openbutler_update::Asset {
    openbutler_update::Asset {
        url: "https://invalid.invalid/placeholder".to_owned(),
        sha256: "0".repeat(64),
        size: 1,
        format: openbutler_update::ArchiveFormat::TarGz,
        entry: "placeholder".to_owned(),
    }
}

/// Where the three binaries live for one install prefix.
pub(super) fn destinations_for(install: &ProductInstall) -> Result<ComponentDestinations, String> {
    let bin = install.prefix.join("bin");
    let exe_suffix = std::env::consts::EXE_SUFFIX;
    let daemon = std::env::current_exe()
        .map_err(|error| format!("could not locate the running build: {error}"))?;
    Ok(ComponentDestinations {
        daemon,
        cli: bin.join(format!("openbutler{exe_suffix}")),
        executor: bin.join(format!("openbutler-executor{exe_suffix}")),
    })
}

/// Spawns the staged helper detached: it outlives this host on purpose.
pub(crate) fn spawn_helper(prepared: &PreparedApply, data_dir: &Path) -> Result<(), String> {
    let mut command = std::process::Command::new(&prepared.helper_path);
    command
        .arg("update-apply")
        .arg("--journal")
        .arg(&prepared.journal_path)
        .env("OPENBUTLER_DATA_DIR", data_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
        .spawn()
        .map_err(|error| format!("could not start the apply helper: {error}"))?;
    Ok(())
}

struct HelperLifecycle {
    data_dir: PathBuf,
    destinations: ComponentDestinations,
    runtime: tokio::runtime::Runtime,
}

fn run_output(program: &Path, args: &[&str], data_dir: &Path) -> Option<(bool, String)> {
    let output = std::process::Command::new(program)
        .args(args)
        .env("OPENBUTLER_DATA_DIR", data_dir)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    Some((output.status.success(), text))
}

fn spawn_detached(program: &Path, args: &[&str], data_dir: &Path) -> Result<(), String> {
    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .env("OPENBUTLER_DATA_DIR", data_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
        .spawn()
        .map_err(|error| format!("could not start {}: {error}", program.display()))?;
    Ok(())
}

impl HelperLifecycle {
    fn executor_running(&self) -> bool {
        match run_output(&self.destinations.executor, &["--status"], &self.data_dir) {
            Some((success, _)) => success,
            None => false,
        }
    }

    fn stop_executor(&self) -> Result<(), String> {
        if !self.destinations.executor.is_file() || !self.executor_running() {
            return Ok(());
        }
        let _ = run_output(&self.destinations.executor, &["--shutdown"], &self.data_dir);
        for _ in 0..50 {
            if !self.executor_running() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err("the executor did not stop".to_owned())
    }

    fn start_executor(&self) -> Result<(), String> {
        if !self.destinations.executor.is_file() {
            return Ok(());
        }
        spawn_detached(&self.destinations.executor, &[], &self.data_dir)
    }
}

impl Lifecycle for HelperLifecycle {
    fn prepare(&mut self) -> Result<(), String> {
        self.stop_executor()
    }

    fn start_new_daemon(&mut self, _version: &str) -> Result<(), String> {
        spawn_detached(&self.destinations.daemon, &["run"], &self.data_dir)
    }

    fn health_daemon(&mut self, version: &str) -> Result<(), String> {
        let probed = run_output(&self.destinations.daemon, &["--version"], &self.data_dir)
            .map(|(_, text)| text)
            .unwrap_or_default();
        if !probed.contains(version) {
            return Err(format!(
                "the new daemon reports `{probed}`, expected {version}"
            ));
        }
        for _ in 0..60 {
            let alive = self
                .runtime
                .block_on(crate::start_lock::host_pid(&self.data_dir));
            if alive.is_some() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        Err("the new daemon did not answer".to_owned())
    }

    fn start_new_executor(&mut self) -> Result<(), String> {
        self.start_executor()
    }

    fn health_executor(&mut self, version: &str) -> Result<(), String> {
        let probed = run_output(&self.destinations.executor, &["--version"], &self.data_dir)
            .map(|(_, text)| text)
            .unwrap_or_default();
        if !probed.contains(version) {
            return Err(format!(
                "the new executor reports `{probed}`, expected {version}"
            ));
        }
        for _ in 0..25 {
            if self.executor_running() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err("the new executor did not come up".to_owned())
    }

    fn resume_previous(&mut self, _from_version: &str) -> Result<(), String> {
        let _ = spawn_detached(&self.destinations.daemon, &["run"], &self.data_dir);
        let _ = self.start_executor();
        Ok(())
    }
}

/// Waits until the start lock is free (the old host exited), probing with a
/// try-lock that is released immediately.
fn wait_lock_free(data_dir: &Path) -> Result<(), String> {
    use fs2::FileExt;
    let lock_path = data_dir.join("daemon.start.lock");
    if let Some(parent) = lock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    for _ in 0..300 {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|error| format!("could not open the start lock: {error}"))?;
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(()),
            Err(_) => {
                drop(file);
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
    Err("the running host did not release the start lock in time".to_owned())
}

/// The helper entrypoint (`openbutlerd update-apply --journal <path>`).
pub fn run(args: &[String]) -> Result<(), String> {
    let journal_path = args
        .windows(2)
        .find(|pair| pair[0] == "--journal")
        .map(|pair| PathBuf::from(&pair[1]))
        .ok_or_else(|| "update-apply needs --journal <path>".to_owned())?;
    let data_dir = crate::config::data_dir();
    let mut journal = Journal::load(&journal_path)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("no journal at {}", journal_path.display()))?;
    let destinations = ComponentDestinations {
        daemon: journal
            .components
            .get("daemon")
            .map(|entry| entry.destination.clone())
            .unwrap_or_default(),
        cli: journal
            .components
            .get("cli")
            .map(|entry| entry.destination.clone())
            .unwrap_or_default(),
        executor: journal
            .components
            .get("executor")
            .map(|entry| entry.destination.clone())
            .unwrap_or_default(),
    };

    wait_lock_free(&data_dir)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("could not start the helper runtime: {error}"))?;
    let mut lifecycle = HelperLifecycle {
        data_dir: data_dir.clone(),
        destinations: destinations.clone(),
        runtime,
    };
    let outcome = execute(&journal_path, &mut journal, &destinations, &mut lifecycle)
        .map_err(|error| error.to_string())?;
    match outcome {
        ApplyOutcome::Committed { version } => {
            write_install_json(&destinations, &version, &journal);
            crate::audit::note(
                &data_dir,
                crate::audit::Evidence {
                    event: "audit.update_applied",
                    actor: "self",
                    user: "",
                    target: "daemon.update",
                    result: "ok",
                    code: &version,
                    source: "helper",
                },
            );
            Ok(())
        }
        ApplyOutcome::RolledBack { reason, .. } => {
            crate::audit::note(
                &data_dir,
                crate::audit::Evidence {
                    event: "audit.update_checked",
                    actor: "self",
                    user: "",
                    target: "daemon.update",
                    result: "ok",
                    code: &format!("rolled_back {reason}"),
                    source: "helper",
                },
            );
            Ok(())
        }
        ApplyOutcome::NotNeeded => Ok(()),
    }
}

fn write_install_json(destinations: &ComponentDestinations, version: &str, journal: &Journal) {
    let Some(prefix) = destinations
        .daemon
        .parent()
        .and_then(|bin| bin.parent())
        .map(Path::to_path_buf)
    else {
        return;
    };
    let mut components = serde_json::Map::new();
    for (name, entry) in &journal.components {
        components.insert(name.clone(), serde_json::json!(entry.version));
    }
    let body = serde_json::json!({
        "product_version": version,
        "components": components,
        "target": journal.target,
        "prefix": prefix,
    });
    let _ = std::fs::write(
        prefix.join("install.json"),
        serde_json::to_vec_pretty(&body).unwrap_or_default(),
    );
}

/// Startup lifecycle: rollback restores the binaries; serving then resumes
/// on the restored set, so start/health are no-ops here.
struct StartupLifecycle;

impl Lifecycle for StartupLifecycle {
    fn prepare(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn start_new_daemon(&mut self, _version: &str) -> Result<(), String> {
        Ok(())
    }
    fn health_daemon(&mut self, _version: &str) -> Result<(), String> {
        Ok(())
    }
    fn start_new_executor(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn health_executor(&mut self, _version: &str) -> Result<(), String> {
        Ok(())
    }
    fn resume_previous(&mut self, _from_version: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Settles an interrupted apply found at startup, before serving.
pub fn recover_on_startup(data_dir: &Path) {
    let journal_path = data_dir.join("updates").join("journal.json");
    let Ok(Some(mut journal)) = Journal::load(&journal_path) else {
        return;
    };
    if !journal.needs_recovery() {
        return;
    }
    let mut lifecycle = StartupLifecycle;
    if let Err(error) = recover(&journal_path, &mut journal, &mut lifecycle) {
        let logger = crate::logging::Logger::for_data_dir(data_dir);
        logger.error(
            "host.log",
            serde_json::json!({"message": format!("update recovery failed: {error}")})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        );
    }
}
