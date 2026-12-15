//! Persisted configuration: the durability boundary first, the schema
//! layer (load, closed parsers, write authority) on top of it.
//!
//! Authority map: `transaction` owns lock/journal/atomic writes, `schema`
//! owns what a document may say, `load` is the only reader of the two
//! files, `save` is the only writer.

use std::path::Path;

pub mod agent_computer;
pub mod backup_schedule;
pub mod listen;
mod load;
pub mod mcp;
pub mod models;
mod remember;
pub mod sandbox;
mod save;
pub mod schema;
pub mod setup;
pub mod transaction;
pub mod trusted_paths;
pub mod update;

pub use load::{config_path, load_secrets, load_settings, settings_path};
pub use remember::remember_provider_model;
pub use save::{save_settings, save_settings_with_secrets};
pub use schema::{
    ApprovalPolicy, ApprovalsReviewer, BackupScheduleSettings, CustodianSettings, DaemonSettings,
    GranularPolicy, McpServerState, PolicySeed, PolicyTriple, ProviderModelSpec, ProviderSecrets,
    ProviderState, RoleBinding, SandboxMode, SecretsStore, SettingsStore, Theme, WorkerCaps,
    default_settings,
};

/// A settings refusal. The message *is* the contract: closed schemas report
/// the known set, ranges report name and bounds, and the wording matches the
/// established surface byte for byte.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
/// Settings load/save failure (the message a client sees).
pub struct SettingsError(pub String);

/// A loaded settings copy. Write authority comes from reading the file
/// first: the revision records what this copy saw, and `save_settings`
/// refuses to replace configuration the copy never read — the guard that
/// stops a defaults object from wiping a live store.
#[derive(Debug)]
/// A loaded settings copy: the store plus its disk revision.
pub struct LoadedSettings {
    pub store: SettingsStore,
    /// `Some(revision)` after a load; `None` only for a store built from
    /// defaults that has never touched disk.
    pub(crate) revision: Option<String>,
}

impl LoadedSettings {
    /// A store with no write history: it may create an empty machine but
    /// must never replace files it did not read.
    pub fn never_loaded(store: SettingsStore) -> Self {
        Self {
            store,
            revision: None,
        }
    }
}

impl std::ops::Deref for LoadedSettings {
    type Target = SettingsStore;

    fn deref(&self) -> &Self::Target {
        &self.store
    }
}

impl std::ops::DerefMut for LoadedSettings {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.store
    }
}

impl From<std::io::Error> for SettingsError {
    fn from(error: std::io::Error) -> Self {
        Self(error.to_string())
    }
}

impl From<transaction::TransactionError> for SettingsError {
    fn from(error: transaction::TransactionError) -> Self {
        Self(error.to_string())
    }
}

/// The live-copy reload a settings save owes the host. Settings
/// handlers depend on this seam instead of naming `dispatch::Host`:
/// the host is the composition root that implements it, so the
/// settings layer never points upward at dispatch to refresh itself.
pub trait SettingsReloader {
    fn reload_settings(&self, data_dir: &Path) -> Result<(), String>;
}

/// The one load → mutate → save → reload sequence every settings
/// write door runs. `mutate` applies the handler's own change to the
/// loaded copy and reports whether anything changed; only a changed
/// copy is saved and reloaded. The sentence mapping stays the
/// handler's: errors flatten to their message here, at the wire seam.
pub fn transact_settings<T>(
    data_dir: &Path,
    reloader: &dyn SettingsReloader,
    mutate: impl FnOnce(&mut LoadedSettings) -> Result<(T, bool), String>,
) -> Result<T, String> {
    let mut loaded = load_settings(data_dir).map_err(|error| error.to_string())?;
    let (value, changed) = mutate(&mut loaded)?;
    if changed {
        save_settings(data_dir, &mut loaded).map_err(|error| error.to_string())?;
        reloader.reload_settings(data_dir)?;
    }
    Ok(value)
}

/// [`transact_settings`] for doors that rewrite the secrets document
/// in the same decision: both copies load first, `mutate` edits store
/// and secrets together, and one journaled pair save lands both.
pub fn transact_settings_with_secrets<T>(
    data_dir: &Path,
    reloader: &dyn SettingsReloader,
    mutate: impl FnOnce(&mut LoadedSettings, &mut SecretsStore) -> Result<(T, bool), String>,
) -> Result<T, String> {
    let mut loaded = load_settings(data_dir).map_err(|error| error.to_string())?;
    let mut secrets = load_secrets(data_dir).map_err(|error| error.to_string())?;
    let (value, changed) = mutate(&mut loaded, &mut secrets)?;
    if changed {
        save_settings_with_secrets(data_dir, &mut loaded, &secrets)
            .map_err(|error| error.to_string())?;
        reloader.reload_settings(data_dir)?;
    }
    Ok(value)
}
