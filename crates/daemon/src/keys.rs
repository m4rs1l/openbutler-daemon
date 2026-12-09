//! The credential store: where secrets live once they leave the
//! filesystem (spec: "Keys leave the filesystem").
//!
//! One trait, two shipped backends. `FileStore` is the legacy
//! `config.yaml` document — the format the migration reads and the
//! authority behind the `OPENBUTLER_KEYS_BACKEND=file` escape hatch.
//! `MemoryStore` is the in-memory double the contract tests run
//! against; the native backend (platform credential manager) lands in
//! the next task behind the same trait.
//!
//! Account names are deterministic and never carry a value:
//! `provider:<id>:key:<n>`, `team-ticket`, `modal:token-id`,
//! `modal:token-secret`.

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

    pub fn team_ticket() -> String {
        "team-ticket".to_owned()
    }

    pub fn modal_token_id() -> String {
        "modal:token-id".to_owned()
    }

    pub fn modal_token_secret() -> String {
        "modal:token-secret".to_owned()
    }

    /// `(provider id, slot)` for a provider account; `None` for the
    /// fixed accounts and anything this vocabulary does not own.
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
        if account == account::team_ticket() {
            return Ok(secrets.team_ticket.clone());
        }
        if account == account::modal_token_id() {
            return Ok(secrets.modal.as_ref().map(|modal| modal.token_id.clone()));
        }
        if account == account::modal_token_secret() {
            return Ok(secrets
                .modal
                .as_ref()
                .map(|modal| modal.token_secret.clone()));
        }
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
        if account == account::team_ticket() {
            secrets.team_ticket = Some(value.to_owned());
            return self.save(&secrets);
        }
        if account == account::modal_token_id() {
            let mut modal =
                secrets
                    .modal
                    .clone()
                    .unwrap_or_else(|| crate::settings::ModalCredentials {
                        token_id: String::new(),
                        token_secret: String::new(),
                    });
            modal.token_id = value.to_owned();
            secrets.modal = Some(modal);
            return self.save(&secrets);
        }
        if account == account::modal_token_secret() {
            let mut modal =
                secrets
                    .modal
                    .clone()
                    .unwrap_or_else(|| crate::settings::ModalCredentials {
                        token_id: String::new(),
                        token_secret: String::new(),
                    });
            modal.token_secret = value.to_owned();
            secrets.modal = Some(modal);
            return self.save(&secrets);
        }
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
        if account == account::team_ticket() {
            secrets.team_ticket = None;
            return self.save(&secrets);
        }
        if account == account::modal_token_id() || account == account::modal_token_secret() {
            secrets.modal = None;
            return self.save(&secrets);
        }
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
        if secrets.team_ticket.is_some() {
            accounts.push(account::team_ticket());
        }
        if let Some(modal) = &secrets.modal {
            if !modal.token_id.is_empty() {
                accounts.push(account::modal_token_id());
            }
            if !modal.token_secret.is_empty() {
                accounts.push(account::modal_token_secret());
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
        keyring::Entry::new(SERVICE, account).map_err(|error| key_error(error.to_string()))
    }
}

impl KeyStore for NativeStore {
    fn get(&self, account: &str) -> Result<Option<String>, KeyError> {
        let entry = Self::entry(account)?;
        match entry.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(key_error(error.to_string())),
        }
    }

    fn set(&mut self, account: &str, value: &str) -> Result<(), KeyError> {
        Self::entry(account)?
            .set_password(value)
            .map_err(|error| key_error(error.to_string()))
    }

    fn delete(&mut self, account: &str) -> Result<(), KeyError> {
        match Self::entry(account)?.delete_credential() {
            Ok(()) => Ok(()),
            Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(key_error(error.to_string())),
        }
    }

    fn list(&self) -> Result<Vec<String>, KeyError> {
        Err(key_error(
            "the platform credential store does not enumerate accounts; the roster lives in the settings",
        ))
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
