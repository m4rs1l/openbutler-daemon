//! Product updates: check the signed umbrella manifest, stage verified
//! payloads in the background, and apply the whole set (daemon, cli,
//! executor) as one journaled transaction through the apply helper — only
//! on command, never automatically, and never while a session is busy.
//!
//! Trust comes from the manifest signature (pinned Ed25519 public key),
//! not from the transport. The daemon's GitHub release index is no longer
//! consulted; component versions move only as the tested umbrella set.

mod apply;
mod check;
mod helper;
mod notify;

use std::path::{Path, PathBuf};
use std::time::Duration;

use openbutler_update::{Components, TrustedKey};

/// The umbrella release endpoints the check reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestEndpoints {
    pub manifest_url: String,
    pub signature_url: String,
}

const UMBRELLA_LATEST: &str = "https://github.com/m4rs1l/openbutler/releases/latest/download";

/// Production manifest endpoints (latest umbrella release).
pub fn production_endpoints() -> ManifestEndpoints {
    ManifestEndpoints {
        manifest_url: format!("{UMBRELLA_LATEST}/release-manifest.json"),
        signature_url: format!("{UMBRELLA_LATEST}/release-manifest.sig"),
    }
}

/// First check after boot (plus jitter), then once a day.
pub const FIRST_CHECK_DELAY: Duration = Duration::from_secs(60);
pub const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Ceiling for one extracted update binary.
pub const MAX_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;

/// The updater engine version this build carries (openbutler-update crate).
/// Matched against the manifest's `min_updater` floor.
pub const UPDATER_VERSION: &str = "0.1.0";

/// The protocol crate version this build speaks (the Cargo pin's version).
pub const PROTOCOL_CRATE_VERSION: &str = "0.1.4";

/// The release key identifier every trusted manifest must name.
pub const RELEASE_KEY_ID: &str = "release-2026-a";

const RELEASE_PUBKEY_HEX: &[u8; 64] =
    b"8677b28ce61bcb62910b0551f2af41d10d9882b24d8371cd5605cc36ada9b1aa";

/// Decodes a 32-byte hex public key at compile time.
const fn decode_pubkey(hex: &[u8; 64]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        out[i] = (nibble(hex[i * 2]) << 4) | nibble(hex[i * 2 + 1]);
        i += 1;
    }
    out
}

const fn nibble(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        b'A'..=b'F' => byte - b'A' + 10,
        _ => 0,
    }
}

/// The pinned release keys this build trusts.
pub fn trusted_keys() -> Vec<TrustedKey> {
    vec![TrustedKey {
        key_id: RELEASE_KEY_ID.to_owned(),
        public_key: decode_pubkey(RELEASE_PUBKEY_HEX),
    }]
}

/// The User-Agent every update fetch sends (GitHub's API rejects UA-less
/// requests with 403).
pub fn user_agent() -> String {
    format!("openbutlerd/{}", env!("CARGO_PKG_VERSION"))
}

/// What the installer recorded for this prefix (`install.json` beside the
/// binaries): the exact set the updater plans from.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct ProductInstall {
    pub product_version: String,
    pub components: Components,
    pub target: String,
    pub prefix: PathBuf,
}

/// Loads the installer record for the running binary's prefix.
pub fn load_install() -> Result<ProductInstall, String> {
    let exe = std::env::current_exe()
        .map_err(|error| format!("could not locate the running build: {error}"))?;
    load_install_at(&exe)
}

/// Loads the installer record beside one binary (`<prefix>/install.json`).
pub fn load_install_at(exe: &Path) -> Result<ProductInstall, String> {
    let bin = exe
        .parent()
        .ok_or_else(|| "the running build has no directory".to_owned())?;
    let prefix = bin
        .parent()
        .ok_or_else(|| "the running build has no prefix".to_owned())?;
    let path = prefix.join("install.json");
    let raw = std::fs::read(&path).map_err(|error| {
        format!(
            "no installer record at {} ({error}); reinstall through the installer first",
            path.display()
        )
    })?;
    serde_json::from_slice(&raw).map_err(|error| {
        format!(
            "installer record {} does not parse: {error}",
            path.display()
        )
    })
}

/// What one check decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The switch in settings is off.
    Disabled,
    /// Nothing newer exists.
    UpToDate,
    /// A newer tested set was downloaded, verified and staged for apply.
    Staged { version: String, staged: PathBuf },
    /// A newer release exists: notification only, nothing fetched. Kept for
    /// the announcement surface; the manifest flow stages inline.
    Available { version: String },
    /// The check itself failed (network, signature, digest): quiet skip.
    Skipped(String),
}

impl Outcome {
    /// What this check records in the audit chain: every outcome a check
    /// produces is a check on record — only the helper's commit claims an
    /// apply.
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

/// The background pass's own audit line: quiet checks (disabled, up to
/// date) land in the structured log; staged/available/skipped stay on the
/// chain.
pub fn record_check(data_dir: &Path, outcome: &Outcome, logger: &crate::logging::Logger) {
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
/// process exits. The switch is re-read every tick. Retrieval stages
/// payloads; the swap waits for the update command.
pub fn spawn(data_dir: PathBuf, logger: crate::logging::Logger) {
    tokio::spawn(async move {
        let jitter = Duration::from_secs(u64::from(std::process::id() % 60));
        tokio::time::sleep(FIRST_CHECK_DELAY + jitter).await;
        loop {
            let switch_on = crate::settings::load_settings(&data_dir)
                .map(|loaded| enabled(&loaded.store))
                .unwrap_or(true);
            if switch_on {
                match load_install() {
                    Ok(install) => {
                        let outcome =
                            check::check_once(&data_dir, &install, &production_endpoints()).await;
                        record_check(&data_dir, &outcome, &logger);
                    }
                    Err(reason) => {
                        record_check(&data_dir, &Outcome::Skipped(reason), &logger);
                    }
                }
            }
            tokio::time::sleep(CHECK_INTERVAL + jitter).await;
        }
    });
}

/// The operator-facing sentence for a check outcome.
pub fn describe(outcome: &Outcome, current: &str) -> String {
    match outcome {
        Outcome::Disabled => "Update retrieval is off.".to_owned(),
        Outcome::UpToDate => format!("Already on {current} - no newer release."),
        Outcome::Available { version } => {
            format!("Version {version} is available; run `openbutler update` to install it.")
        }
        Outcome::Skipped(error) => format!("The update check did not complete: {error}"),
        Outcome::Staged { version, .. } => {
            format!("Update {version} downloaded and verified.")
        }
    }
}

#[cfg(test)]
pub(crate) use apply::replacing_host_command;
pub(crate) use apply::spawn_for_restart;
pub use check::{check_once, check_once_with_keys};
pub(crate) use helper::{prepare_apply, spawn_helper};
pub use helper::{recover_on_startup, run as run_helper};
pub use openbutler_update::parse_version_triple as parse_version;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn every_outcome_has_a_sentence() {
        assert_eq!(
            describe(&Outcome::Disabled, "2026.12.14"),
            "Update retrieval is off."
        );
        assert_eq!(
            describe(&Outcome::UpToDate, "2026.12.14"),
            "Already on 2026.12.14 - no newer release."
        );
        let available = describe(
            &Outcome::Available {
                version: "2026.12.15".to_owned(),
            },
            "2026.12.14",
        );
        assert!(available.contains("2026.12.15"), "{available}");

        let staged = describe(
            &Outcome::Staged {
                version: "2026.12.15".to_owned(),
                staged: PathBuf::from("x"),
            },
            "2026.12.14",
        );
        assert!(staged.contains("2026.12.15"), "{staged}");

        let skipped = describe(&Outcome::Skipped("network".to_owned()), "2026.12.14");
        assert!(skipped.contains("network"), "{skipped}");
    }

    #[test]
    fn the_pinned_release_key_decodes() {
        let keys = trusted_keys();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].key_id, RELEASE_KEY_ID);
        assert_eq!(keys[0].public_key[0], 0x86);
        assert_eq!(keys[0].public_key[31], 0xaa);
    }

    #[test]
    fn an_installer_record_round_trips() {
        let dir = std::env::temp_dir().join(format!("ob-install-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("openbutlerd");
        std::fs::write(&exe, b"bin").unwrap();
        std::fs::write(
            dir.join("install.json"),
            br#"{"product_version":"2026.12.14","components":{"daemon":"0.2.5","cli":"0.0.27","executor":"0.1.2"},"target":"linux-amd64","prefix":"/tmp/nowhere"}"#,
        )
        .unwrap();
        let install = load_install_at(&exe).expect("the record loads");
        assert_eq!(install.product_version, "2026.12.14");
        assert_eq!(install.components.daemon, "0.2.5");
        let _ = std::fs::remove_dir_all(&dir);

        let missing = load_install_at(&exe).expect_err("a missing record refuses");
        assert!(missing.contains("installer record"), "{missing}");
    }

    /// The replacing host is started in handover mode everywhere a live
    /// host is being replaced, so the contender waits out the lock instead
    /// of refusing.
    #[test]
    fn the_replacing_host_is_started_in_handover_mode() {
        let command = replacing_host_command(Path::new("openbutlerd"));
        let args: Vec<String> = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["run", "--handover"]);
    }

    /// Only the daemon's own binary may be relaunched.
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
