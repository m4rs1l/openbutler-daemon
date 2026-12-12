//! The credential store: where secrets live once they leave the
//! filesystem (spec: "Keys leave the filesystem").
//!
//! One trait, two shipped backends. `FileStore` is the legacy
//! `config.yaml` document — the format the migration reads and the
//! authority behind the `OPENBUTLER_KEYS_BACKEND=file` escape hatch.
//! `MemoryStore` is the in-memory double the contract tests run
//! against; the native backend (platform credential manager) ships
//! behind the same trait.
//!
//! Account names are deterministic and never carry a value:
//! `provider:<id>:key:<n>`. (The team ticket and the modal pair left
//! the product with their features; a config that still names them
//! parses and is ignored, like every other removed key.)

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

/// Why one store operation failed. The message never carries a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyError(String);

impl fmt::Display for KeyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for KeyError {}

fn key_error(message: impl Into<String>) -> KeyError {
    KeyError(message.into())
}

/// The keyring service every native account sits under.
pub const SERVICE: &str = "openbutler";

/// The account names: one vocabulary the backends share.
pub mod account {
    /// A provider key at a dense slot (`keySlots` in the public
    /// settings carry the roster; slots are positions, not ids).
    pub fn provider_key(id: &str, slot: usize) -> String {
        format!("provider:{id}:key:{slot}")
    }

    /// `(provider id, slot)` for a provider account; `None` for
    /// anything this vocabulary does not own.
    pub fn provider_parts(account: &str) -> Option<(String, usize)> {
        let rest = account.strip_prefix("provider:")?;
        let (id, slot) = rest.split_once(":key:")?;
        let slot: usize = slot.parse().ok()?;
        Some((id.to_owned(), slot))
    }
}

/// Where a secret lives. Every method answers errors that name the
/// account, never the value.
pub trait KeyStore: Send + Sync {
    fn get(&self, account: &str) -> Result<Option<String>, KeyError>;
    fn set(&mut self, account: &str, value: &str) -> Result<(), KeyError>;
    fn delete(&mut self, account: &str) -> Result<(), KeyError>;
    /// Every account this store holds, lexicographically ordered.
    fn list(&self) -> Result<Vec<String>, KeyError>;
}

/// The legacy `config.yaml` document, through the settings pair's own
/// parse and save path — one authority for the file format.
pub struct FileStore {
    data_dir: PathBuf,
}

impl FileStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_owned(),
        }
    }

    fn load(&self) -> Result<crate::settings::SecretsStore, KeyError> {
        crate::settings::load_secrets(&self.data_dir).map_err(|error| key_error(error.to_string()))
    }

    fn save(&self, secrets: &crate::settings::SecretsStore) -> Result<(), KeyError> {
        let mut loaded = crate::settings::load_settings(&self.data_dir)
            .map_err(|error| key_error(error.to_string()))?;
        crate::settings::save_settings_with_secrets(&self.data_dir, &mut loaded, secrets)
            .map_err(|error| key_error(error.to_string()))
    }
}

impl KeyStore for FileStore {
    fn get(&self, account: &str) -> Result<Option<String>, KeyError> {
        let secrets = self.load()?;
        let Some((id, slot)) = account::provider_parts(account) else {
            return Err(key_error(format!("unknown account `{account}`")));
        };
        Ok(secrets
            .providers
            .get(&id)
            .and_then(|provider| provider.keys.get(slot))
            .cloned())
    }

    fn set(&mut self, account: &str, value: &str) -> Result<(), KeyError> {
        let mut secrets = self.load()?;
        let Some((id, slot)) = account::provider_parts(account) else {
            return Err(key_error(format!("unknown account `{account}`")));
        };
        let entry = secrets
            .providers
            .entry(id)
            .or_insert_with(|| crate::settings::ProviderSecrets { keys: Vec::new() });
        if slot > entry.keys.len() {
            return Err(key_error(format!(
                "slot {slot} leaves a gap in `{account}`"
            )));
        }
        if slot == entry.keys.len() {
            entry.keys.push(value.to_owned());
        } else {
            entry.keys[slot] = value.to_owned();
        }
        self.save(&secrets)
    }

    fn delete(&mut self, account: &str) -> Result<(), KeyError> {
        let mut secrets = self.load()?;
        let Some((id, slot)) = account::provider_parts(account) else {
            return Err(key_error(format!("unknown account `{account}`")));
        };
        let Some(entry) = secrets.providers.get_mut(&id) else {
            return Ok(());
        };
        if slot < entry.keys.len() {
            entry.keys.remove(slot);
        }
        if entry.keys.is_empty() {
            secrets.providers.remove(&id);
        }
        self.save(&secrets)
    }

    fn list(&self) -> Result<Vec<String>, KeyError> {
        let secrets = self.load()?;
        let mut accounts: Vec<String> = Vec::new();
        for (id, provider) in &secrets.providers {
            for slot in 0..provider.keys.len() {
                accounts.push(account::provider_key(id, slot));
            }
        }
        accounts.sort();
        Ok(accounts)
    }
}

/// The in-memory double: the contract suite runs against it beside the
/// file backend, and later phases inject fakes through the same trait.
#[derive(Default)]
pub struct MemoryStore {
    values: BTreeMap<String, String>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl KeyStore for MemoryStore {
    fn get(&self, account: &str) -> Result<Option<String>, KeyError> {
        Ok(self.values.get(account).cloned())
    }

    fn set(&mut self, account: &str, value: &str) -> Result<(), KeyError> {
        self.values.insert(account.to_owned(), value.to_owned());
        Ok(())
    }

    fn delete(&mut self, account: &str) -> Result<(), KeyError> {
        self.values.remove(account);
        Ok(())
    }

    fn list(&self) -> Result<Vec<String>, KeyError> {
        Ok(self.values.keys().cloned().collect())
    }
}

/// Which backend this process answers with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    File,
    Native,
}

/// The platform credential manager: Windows Credential Manager,
/// Apple Keychain or Linux Secret Service through the keyring crate's
/// v1 surface. The platform store cannot enumerate accounts — the
/// roster lives in the settings, and `list` says so out loud.
#[derive(Debug, Default, Clone, Copy)]
pub struct NativeStore;

impl NativeStore {
    pub fn new() -> Self {
        Self
    }

    fn entry(account: &str) -> Result<keyring::Entry, KeyError> {
        keyring::Entry::new(SERVICE, account).map_err(map_key_error)
    }
}

impl KeyStore for NativeStore {
    fn get(&self, account: &str) -> Result<Option<String>, KeyError> {
        let entry = Self::entry(account)?;
        match entry.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(map_key_error(error)),
        }
    }

    fn set(&mut self, account: &str, value: &str) -> Result<(), KeyError> {
        Self::entry(account)?
            .set_password(value)
            .map_err(map_key_error)
    }

    fn delete(&mut self, account: &str) -> Result<(), KeyError> {
        match Self::entry(account)?.delete_credential() {
            Ok(()) => Ok(()),
            Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(map_key_error(error)),
        }
    }

    fn list(&self) -> Result<Vec<String>, KeyError> {
        Err(key_error(
            "the platform credential store does not enumerate accounts; the roster lives in the settings",
        ))
    }
}

/// Cleared at startup when the native store cannot construct
/// (Linux without kernel keyutils); the status screen reads it.
static NATIVE_STORE_OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Registers the platform default credential store for this process.
/// Linux has no compiled-in default (the keyring v1 feature set is
/// apple+windows only), so the kernel-keyutils store is set
/// explicitly at startup — without it every `Entry::new` on Linux
/// fails with NoDefaultStore. Windows/macOS auto-register theirs.
/// Best-effort: a store that cannot construct leaves the translated
/// refusal in place of the crate's raw sentence.
pub fn init_native_store() {
    #[cfg(target_os = "linux")]
    {
        match linux_keyutils_keyring_store::Store::new() {
            Ok(store) => {
                keyring_core::set_default_store(store);
            }
            Err(error) => {
                // Loud, not silent: a daemon that cannot reach its
                // credential store must say so at startup (status
                // screen included), not fail opaquely at the first
                // key read. The env file backend remains the
                // operator's explicit escape.
                NATIVE_STORE_OK.store(false, std::sync::atomic::Ordering::SeqCst);
                eprintln!(
                    "openbutlerd: credential store unavailable: {error}. Provider keys cannot be read or written. Fix the OS keyring, or run with OPENBUTLER_KEYS_BACKEND=file."
                );
            }
        }
    }
}

/// Whether this process's selected credential backend can serve
/// reads: the file backend always can; the native backend can when
/// startup registered it. Read by the status screen so a degraded
/// store is visible before the first failed turn.
pub fn credential_store_available() -> bool {
    matches!(backend_kind(), BackendKind::File)
        || NATIVE_STORE_OK.load(std::sync::atomic::Ordering::SeqCst)
}

/// The one translation every keyring failure passes through: a
/// missing default store gets this host's own fixed sentence (the
/// crate's wording reads like a setup the operator forgot to do;
/// on Linux it meant our build never registered one). Everything
/// else keeps the crate's sentence.
fn map_key_error(error: keyring::Error) -> KeyError {
    match error {
        keyring::Error::NoDefaultStore => key_error(
            "The credential store is not available on this host, so provider keys cannot be read. Fix the OS keyring, or run the daemon with OPENBUTLER_KEYS_BACKEND=file and add the key with: openbutler keys add <provider>.",
        ),
        other => key_error(other.to_string()),
    }
}

/// A test-only override: the windows-gated suite forces the native
/// backend even though cargo's test environment selects the file
/// document. Production never calls this.
static OVERRIDE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Force the backend for this process (tests only).
pub fn force_backend_for_tests(kind: BackendKind) {
    OVERRIDE.store(
        match kind {
            BackendKind::File => 1,
            BackendKind::Native => 2,
        },
        std::sync::atomic::Ordering::Relaxed,
    );
}

fn override_kind() -> Option<BackendKind> {
    match OVERRIDE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => Some(BackendKind::File),
        2 => Some(BackendKind::Native),
        _ => None,
    }
}

/// The backend this process uses: `OPENBUTLER_KEYS_BACKEND=file` picks
/// the legacy document (the CI/headless escape), everything else the
/// platform store — the spec's default.
pub fn backend_kind() -> BackendKind {
    if let Some(kind) = override_kind() {
        return kind;
    }
    match std::env::var("OPENBUTLER_KEYS_BACKEND").as_deref() {
        Ok("file") => BackendKind::File,
        _ => BackendKind::Native,
    }
}

/// The store for this process. Callers hold it mutably for writes.
pub fn backend(data_dir: &Path) -> Box<dyn KeyStore> {
    match backend_kind() {
        BackendKind::File => Box::new(FileStore::new(data_dir)),
        BackendKind::Native => Box::new(NativeStore::new()),
    }
}

// --- the migration -----------------------------------------------------------

/// What one migration run did. The failure list carries account names
/// only, never values.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    /// Entries whose value the store proved by reading it back.
    pub imported: usize,
    /// Entries still living in the file document after the run.
    pub left_in_file: usize,
    /// Accounts the store refused or could not confirm; the file copy
    /// of each one stays put.
    pub failures: Vec<String>,
}

/// The boot-time entry point: the file document moves into whatever
/// backend this process selected. Under the file backend there is
/// nothing to migrate - the file already is the store - so the hatch
/// skips the walk entirely.
pub fn migrate_file_secrets(data_dir: &Path) -> Result<MigrationReport, KeyError> {
    if matches!(backend_kind(), BackendKind::File) {
        return Ok(MigrationReport::default());
    }
    let mut store = backend(data_dir);
    migrate_into(data_dir, &mut *store)
}

/// The crash-safe walk: set, read the value back, and only then let
/// the file copy leave. A failure at any step stops the walk with the
/// file entry still in place (the store may already hold a copy; the
/// rerun overwrites it and finishes the removal) - the store is never
/// the side that loses. One audit event per confirmed account.
pub fn migrate_into(
    data_dir: &Path,
    store: &mut dyn KeyStore,
) -> Result<MigrationReport, KeyError> {
    let mut secrets =
        crate::settings::load_secrets(data_dir).map_err(|error| key_error(error.to_string()))?;
    let mut entries: Vec<(String, String)> = Vec::new();
    for (id, provider) in &secrets.providers {
        for (slot, key) in provider.keys.iter().enumerate() {
            entries.push((account::provider_key(id, slot), key.clone()));
        }
    }
    if entries.is_empty() {
        return Ok(MigrationReport::default());
    }

    let mut report = MigrationReport::default();
    let mut imported: Vec<String> = Vec::new();
    for (account_name, value) in &entries {
        if store.set(account_name, value).is_err() {
            report.failures.push(account_name.clone());
            break;
        }
        match store.get(account_name) {
            Ok(Some(back)) if &back == value => {}
            _ => {
                report.failures.push(account_name.clone());
                break;
            }
        }
        imported.push(account_name.clone());
        crate::audit::note(
            data_dir,
            crate::audit::Evidence {
                event: "audit.key_changed",
                actor: "local",
                user: "",
                target: account_name,
                result: "ok",
                code: "migrated",
                source: "pipe",
            },
        );
    }
    for account_name in &report.failures {
        crate::audit::note(
            data_dir,
            crate::audit::Evidence {
                event: "audit.refused",
                actor: "local",
                user: "",
                target: account_name,
                result: "failed",
                code: "migrate",
                source: "pipe",
            },
        );
    }
    if !imported.is_empty() {
        // Remove imported slots highest-first so dense slots keep
        // their meaning while the vec shrinks.
        let mut by_provider: std::collections::BTreeMap<String, Vec<usize>> =
            std::collections::BTreeMap::new();
        for account_name in &imported {
            if let Some((id, slot)) = account::provider_parts(account_name) {
                by_provider.entry(id).or_default().push(slot);
            }
        }
        for (id, slots) in &mut by_provider {
            slots.sort_unstable_by(|left, right| right.cmp(left));
            if let Some(provider) = secrets.providers.get_mut(id) {
                for slot in slots {
                    if *slot < provider.keys.len() {
                        provider.keys.remove(*slot);
                    }
                }
            }
        }
        let mut loaded = crate::settings::load_settings(data_dir)
            .map_err(|error| key_error(error.to_string()))?;
        crate::settings::save_settings_with_secrets(data_dir, &mut loaded, &secrets)
            .map_err(|error| key_error(error.to_string()))?;
    }

    report.imported = imported.len();
    let after =
        crate::settings::load_secrets(data_dir).map_err(|error| key_error(error.to_string()))?;
    report.left_in_file = after
        .providers
        .values()
        .map(|provider| provider.keys.len())
        .sum::<usize>();
    Ok(report)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::map_key_error;

    #[test]
    fn a_missing_default_store_gets_the_translated_sentence() {
        let error = map_key_error(keyring::Error::NoDefaultStore);
        assert_eq!(
            error.to_string(),
            "The credential store is not available on this host, so provider keys cannot be read. Fix the OS keyring, or run the daemon with OPENBUTLER_KEYS_BACKEND=file and add the key with: openbutler keys add <provider>.",
            "the crate's setup-sounding sentence never reaches the operator"
        );
    }
}
