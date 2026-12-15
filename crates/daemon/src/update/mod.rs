//! Patch updates: retrieve in the background, replace only on command.
//!
//! The industry split the owner approved - the daemon may download and
//! verify a newer **patch** release on its own (that half is harmless:
//! nothing running changes), but the swap waits for `openbutler daemon
//! update`. A minor or major release is news only: it is announced and
//! never fetched, so an incompatible build never lands on disk by
//! itself.
//!
//! Retrieve, in order: the release index (ETag kept across checks), the
//! chosen asset and `SHA256SUMS`, a digest match, then a staged copy
//! under `<data>/updates/<version>/`. Any failure is a quiet skip -
//! a bad network day must not punish the running build - and the
//! notification of a staged update dedupes per version, so the inbox
//! says it once.

mod apply;
mod check;
mod download;
mod notify;
mod stage;
mod verify;

use std::path::PathBuf;
use std::time::Duration;

/// The daemon's own release index.
pub const RELEASES_URL: &str = "https://api.github.com/repos/m4rs1l/openbutler-daemon";

/// First check after boot (plus jitter), then once a day.
pub const FIRST_CHECK_DELAY: Duration = Duration::from_secs(60);
pub const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// A release asset is a compressed binary bundle; nothing near this
/// size belongs in an update.
const MAX_ASSET_BYTES: u64 = 128 * 1024 * 1024;

/// What one check decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The switch in settings is off.
    Disabled,
    /// Nothing newer exists.
    UpToDate,
    /// A patch release was downloaded, verified and staged for `daemon update`.
    Staged { version: String, staged: PathBuf },
    /// A newer minor/major exists: notification only, nothing fetched.
    Available { version: String },
    /// The check itself failed (network, shape, digest): quiet skip.
    Skipped(String),
}

impl Outcome {
    /// What this check records in the audit chain: every outcome a check
    /// produces is a check on record - only the arm that swaps the binary
    /// ever claims an apply. One authority so the synchronized command and
    /// the background pass write the same words.
    pub fn audit_facts(&self) -> (&'static str, String) {
        (
            "audit.update_checked",
            match self {
                Self::Disabled => "disabled".to_owned(),
                Self::UpToDate => "up_to_date".to_owned(),
                Self::Available { version } => format!("available {version}"),
                Self::Skipped(reason) => reason.clone(),
                Self::Staged { version, .. } => format!("staged {version}"),
            },
        )
    }
}

/// The background pass's own audit line: the daily check the operator
/// never asked for still reaches the chain, tagged by its source. Public
/// so the suite pins the words the loop writes.
pub fn record_check(
    data_dir: &std::path::Path,
    outcome: &Outcome,
    logger: &crate::logging::Logger,
) {
    // Scheduled checks that changed nothing are operational news,
    // not chain entries: they land in the structured log. Staged,
    // available, and skipped outcomes stay on the audit chain.
    if matches!(outcome, Outcome::Disabled | Outcome::UpToDate) {
        logger.info(
            "update.checked",
            serde_json::json!({"code": outcome.audit_facts().1, "source": "scheduled"})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        );
        return;
    }
    let (event, code) = outcome.audit_facts();
    crate::audit::note(
        data_dir,
        crate::audit::Evidence {
            event,
            actor: "self",
            user: "",
            target: "daemon.update",
            result: "ok",
            code: &code,
            source: "scheduled",
        },
    );
}

/// The retrieval switch: on unless the settings say otherwise.
pub fn enabled(store: &crate::settings::SettingsStore) -> bool {
    store.update_enabled.unwrap_or(true)
}

/// The background check: one jittered first pass, then daily, until the
/// process exits. The switch is re-read every tick, so `updateEnabled`
/// takes effect without a restart, and retrieval stays retrieval - the
/// swap waits for `openbutler daemon update`.
pub fn spawn(data_dir: PathBuf, logger: crate::logging::Logger) {
    let current = env!("CARGO_PKG_VERSION").to_owned();
    tokio::spawn(async move {
        // Jitter from the pid: a fleet staggers across the first minute
        // instead of hitting the release index in lockstep.
        let jitter = Duration::from_secs(u64::from(std::process::id() % 60));
        tokio::time::sleep(FIRST_CHECK_DELAY + jitter).await;
        loop {
            let switch_on = crate::settings::load_settings(&data_dir)
                .map(|loaded| enabled(&loaded.store))
                .unwrap_or(true);
            if switch_on {
                let outcome = check_once(&data_dir, &current, RELEASES_URL).await;
                // The chain records this pass like the synchronized one: a
                // check that nobody asked for is still a check on record.
                record_check(&data_dir, &outcome, &logger);
            }
            tokio::time::sleep(CHECK_INTERVAL + jitter).await;
        }
    });
}

/// The operator-facing sentence for a check that will not (or cannot)
/// apply anything: the synchronized `daemon.update` path shows this for
/// every non-staged outcome.
pub fn describe(outcome: &Outcome, current: &str) -> String {
    match outcome {
        Outcome::Disabled => "Update retrieval is off.".to_owned(),
        Outcome::UpToDate => format!("Already on {current} - no newer release."),
        Outcome::Available { version } => format!(
            "Version {version} is a larger release: fetch it from the releases page; only patches arrive by command."
        ),
        Outcome::Skipped(error) => format!("The update check did not complete: {error}"),
        Outcome::Staged { version, .. } => format!("Update {version} downloaded and verified."),
    }
}

#[cfg(test)]
use apply::replacing_host_command;
pub(crate) use apply::spawn_for_restart;
#[cfg(test)]
use download::release_index_url;

pub use apply::{apply, verify_replacement};
pub use check::check_once;
pub use download::asset_name;
pub(crate) use download::parse_version;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    /// `fs::write` creates a file without the execute bit, and a spawn of
    /// such a file fails with EPERM (observed live on a linux host: staged
    /// 664, `Could not start the new build: Permission denied (os error 13)`).
    #[cfg(unix)]
    #[test]
    fn a_host_binary_written_without_the_execute_bit_gains_it() {
        use super::apply::make_executable;
        use std::os::unix::fs::PermissionsExt;
        let directory = std::env::temp_dir().join(format!("ob-exec-test-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("openbutlerd");
        std::fs::write(&file, b"binary").unwrap();
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o111,
            0
        );
        make_executable(&file).unwrap();
        assert_ne!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o111,
            0,
            "the staged host must be executable before the spawn"
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// The production constant is the ROOT the composer expects: appending
    /// `/releases/latest` once must land on the canonical index URL. A
    /// constant that already carries the path composes a doubled path and
    /// GitHub answers 404; the loopback suite cannot see that because its
    /// root never carries a path.
    #[test]
    fn the_release_index_root_composes_the_canonical_index_url() {
        assert_eq!(
            release_index_url(RELEASES_URL),
            "https://api.github.com/repos/m4rs1l/openbutler-daemon/releases/latest"
        );
    }

    /// The synchronized path answers every non-staged outcome with its own
    /// sentence - the operator never sees a struct or an enum.
    #[test]
    fn every_outcome_has_a_sentence() {
        assert_eq!(
            describe(&Outcome::Disabled, "0.0.13"),
            "Update retrieval is off."
        );
        assert_eq!(
            describe(&Outcome::UpToDate, "0.0.13"),
            "Already on 0.0.13 - no newer release."
        );
        let available = describe(
            &Outcome::Available {
                version: "0.1.0".to_owned(),
            },
            "0.0.13",
        );
        assert!(available.contains("larger release"), "{available}");
        let staged = describe(
            &Outcome::Staged {
                version: "0.0.14".to_owned(),
                staged: PathBuf::from("x"),
            },
            "0.0.13",
        );
        assert!(staged.contains("0.0.14"), "{staged}");
        let skipped = describe(&Outcome::Skipped("network".to_owned()), "0.0.13");
        assert!(skipped.contains("network"), "{skipped}");
    }

    /// The swap: previous build kept as `.old`, staged bytes in place, the
    /// replacement started. The stand-in executable is the platform's own
    /// shell (copied): it runs with any argument and exits, so the spawn
    /// path is real while nothing of ours is executed by mistake.
    #[test]
    fn apply_swaps_keeps_a_backup_and_starts_the_replacement() {
        let dir = std::env::temp_dir().join(format!("ob-apply-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("openbutlerd-test.exe");
        let staged = dir.join("staged");
        let stand_in = if cfg!(windows) {
            std::path::PathBuf::from(
                std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into()),
            )
            .join("System32\\cmd.exe")
        } else {
            std::path::PathBuf::from("/bin/sh")
        };
        std::fs::copy(&stand_in, &exe).unwrap();
        // The staged payload is a runnable stand-in too: `apply` spawns the
        // installed bytes, so they must actually execute.
        std::fs::copy(&stand_in, &staged).unwrap();

        let (sentence, _child) = apply(&exe, &staged, "9.9.9").unwrap();
        assert!(sentence.contains("9.9.9"), "{sentence}");
        assert_eq!(
            std::fs::read(&exe).unwrap(),
            std::fs::read(&staged).unwrap(),
            "the staged bytes are in place"
        );
        assert!(
            exe.with_extension("old").exists(),
            "the previous build is kept as .old"
        );
        for _ in 0..20 {
            if std::fs::remove_dir_all(&dir).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    /// A staged file that cannot be copied leaves the running build alone.
    #[test]
    fn a_missing_staged_binary_restores_the_previous_build() {
        let dir = std::env::temp_dir().join(format!("ob-apply-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("openbutlerd-test");
        let original = b"the-old-build";
        std::fs::write(&exe, original).unwrap();

        let error = apply(&exe, &dir.join("absent"), "9.9.9").unwrap_err();
        assert!(error.contains("staged"), "{error}");
        assert_eq!(
            std::fs::read(&exe).unwrap(),
            original,
            "the old build is back"
        );
        assert!(
            !exe.with_extension("old").exists(),
            "no backup was left behind"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A replacement that dies within the smoke window rolls back on its
    /// own: the previous build comes back into place, the caller gets the
    /// failure - no manual recovery, ever.
    #[test]
    fn an_early_exiting_replacement_is_rolled_back_automatically() {
        let dir = std::env::temp_dir().join(format!("ob-apply-smoke-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("openbutlerd-test");
        let original = b"the-old-build";
        std::fs::write(&exe, original).unwrap();
        // Simulate `apply`'s post-swap state: the dead new binary sits at
        // `exe`, the previous build waits as `.old`.
        std::fs::write(&exe, b"the-broken-new-build").unwrap();
        std::fs::write(exe.with_extension("old"), original).unwrap();

        // A child that exits immediately - the boot-crash stand-in.
        let child = {
            #[cfg(windows)]
            let mut command = {
                let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".to_owned());
                std::process::Command::new(std::path::Path::new(&windir).join("System32\\cmd.exe"))
            };
            #[cfg(not(windows))]
            let mut command = std::process::Command::new("/bin/sh");
            #[cfg(windows)]
            command.args(["/c", "exit", "1"]);
            #[cfg(not(windows))]
            command.args(["-c", "exit 1"]);
            command.spawn().unwrap()
        };

        let error = verify_replacement(child, &exe).unwrap_err();
        assert!(error.contains("previous build was restored"), "{error}");
        assert_eq!(
            std::fs::read(&exe).unwrap(),
            original,
            "the previous build is back in place automatically"
        );
        assert!(
            !exe.with_extension("old").exists(),
            "the backup was consumed by the restore"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod restart_guard_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::spawn_for_restart;

    /// One command builder feeds both replacement paths (the update swap
    /// and the warm restart), so the handover mode cannot drift off one of
    /// them: without it the contender refuses with "already running" and
    /// the replacement dies in its first second.
    #[test]
    fn the_replacing_host_is_started_in_handover_mode() {
        let command = super::replacing_host_command(std::path::Path::new("openbutlerd"));
        let args: Vec<String> = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["run", "--handover"]);
    }

    /// Only the daemon's own binary is relaunched: any other program is
    /// refused with a sentence, so a mis-pointed host never starts the
    /// wrong process - and a missing file fails honestly too.
    #[test]
    fn only_the_daemon_binary_may_be_relaunched() {
        let dir = std::env::temp_dir().join(format!("ob-restart-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let wrong = dir.join(format!("not-the-host{}", std::env::consts::EXE_SUFFIX));
        let error = spawn_for_restart(&wrong).expect_err("a foreign program refuses");
        assert!(error.contains("is not openbutlerd"), "{error}");

        let missing = dir.join(format!("openbutlerd{}", std::env::consts::EXE_SUFFIX));
        let error = spawn_for_restart(&missing).expect_err("spawn needs a real file");
        assert!(
            error.contains("Could not start the replacement host"),
            "{error}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
