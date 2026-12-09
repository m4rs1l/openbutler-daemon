//! The one-time file-to-store migration: every value moves, the file
//! empties, a rerun changes nothing, and a failure keeps the file
//! entry (Review Focus: crash-safe direction, never the reverse).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::temp_data_dir;
use openbutler_daemon::keys::{
    FileStore, KeyStore, MemoryStore, account, migrate_file_secrets, migrate_into,
};
use openbutler_daemon::settings::load_secrets;

/// A legacy document: the acme provider with two dense slots.
fn seed_full_document(dir: &Path) {
    let mut store = FileStore::new(dir);
    store
        .set(&account::provider_key("acme", 0), "sk-alpha")
        .expect("slot0");
    store
        .set(&account::provider_key("acme", 1), "sk-beta")
        .expect("slot1");
}

/// A store whose read-back never matches what was written: the verify
/// step fails after a successful set - the exact moment the file copy
/// must stay put.
struct PoisonStore {
    inner: MemoryStore,
}

impl KeyStore for PoisonStore {
    fn get(&self, account: &str) -> Result<Option<String>, KeyError> {
        self.inner
            .get(account)
            .map(|value| value.map(|_| "mismatch".to_owned()))
    }

    fn set(&mut self, account: &str, value: &str) -> Result<(), KeyError> {
        self.inner.set(account, value)
    }

    fn delete(&mut self, account: &str) -> Result<(), KeyError> {
        self.inner.delete(account)
    }

    fn list(&self) -> Result<Vec<String>, KeyError> {
        self.inner.list()
    }
}

use openbutler_daemon::keys::KeyError;

#[test]
fn migration_moves_every_secret_and_empties_the_file() {
    let dir = temp_data_dir("migrate-all");
    seed_full_document(&dir);

    let mut store = MemoryStore::new();
    let report = migrate_into(&dir, &mut store).expect("migration runs");
    assert_eq!(report.imported, 2, "the provider's two slots");
    assert_eq!(report.left_in_file, 0, "the file holds no values");
    assert!(report.failures.is_empty(), "{:?}", report.failures);

    assert_eq!(
        store.get(&account::provider_key("acme", 0)).unwrap(),
        Some("sk-alpha".to_owned())
    );
    assert_eq!(
        store.get(&account::provider_key("acme", 1)).unwrap(),
        Some("sk-beta".to_owned())
    );

    let after = load_secrets(&dir).expect("the emptied file still parses");
    assert_eq!(
        after
            .providers
            .get("acme")
            .map(|provider| provider.keys.len()),
        Some(0),
        "the provider's values left the file"
    );

    // Review Focus: no value ever reaches the audit chain - accounts
    // and tails only.
    let entries = openbutler_daemon::audit::query(
        &dir,
        &openbutler_daemon::audit::Filters {
            limit: 1000,
            event: None,
            actor: None,
            result: None,
            since: None,
            until: None,
        },
    );
    let dump = serde_json::to_string(&entries).expect("audit serializes");
    assert!(!dump.contains("sk-alpha"), "no value in the audit: {dump}");
    assert!(!dump.contains("sk-beta"), "no value in the audit: {dump}");
    assert!(
        dump.contains("provider:acme:key:0"),
        "the account names the events: {dump}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn migration_is_idempotent() {
    let dir = temp_data_dir("migrate-twice");
    seed_full_document(&dir);

    let mut store = MemoryStore::new();
    let first = migrate_into(&dir, &mut store).expect("first run");
    assert_eq!(first.imported, 2);
    let snapshot = store.list().expect("roster");

    let second = migrate_into(&dir, &mut store).expect("second run");
    assert_eq!(second.imported, 0, "the rerun imports nothing");
    assert_eq!(second.left_in_file, 0);
    assert!(second.failures.is_empty());
    assert_eq!(
        store.list().expect("roster"),
        snapshot,
        "the store is untouched by the rerun"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_read_back_keeps_the_file_entry() {
    let dir = temp_data_dir("migrate-poison");
    seed_full_document(&dir);

    let mut store = PoisonStore {
        inner: MemoryStore::new(),
    };
    let report = migrate_into(&dir, &mut store).expect("migration runs");
    assert_eq!(report.imported, 0, "nothing was confirmed");
    assert_eq!(
        report.failures,
        vec![account::provider_key("acme", 0)],
        "the first account names the failure"
    );
    assert_eq!(report.left_in_file, 2, "every entry stayed in the file");

    let after = load_secrets(&dir).expect("the file still parses");
    assert_eq!(
        after
            .providers
            .get("acme")
            .map(|provider| provider.keys.len()),
        Some(2),
        "the file copy never left - the store is never the side that loses"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_empty_secrets_document_parses() {
    let dir = temp_data_dir("migrated-shape");
    // The exact shape Task5's removal leaves behind: the document is
    // valid YAML with an empty provider roster and no other key.
    std::fs::write(dir.join("config.yaml"), "providers: {}\n").expect("write the migrated shape");
    let after = load_secrets(&dir).expect("the migrated document parses");
    assert!(after.providers.is_empty(), "no provider holds a value");
    let report = migrate_file_secrets(&dir).expect("rerun over the shape");
    assert_eq!(report, Default::default(), "nothing left to import");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn booting_over_a_migrated_file_touches_nothing() {
    let dir = temp_data_dir("migrated-zero-write");
    seed_full_document(&dir);
    let mut store = MemoryStore::new();
    migrate_into(&dir, &mut store).expect("first migration");
    let migrated = std::fs::read(dir.join("config.yaml")).expect("config bytes");
    let roster = store.list().expect("roster");

    // The next boot walks the file again: a zero-write rerun.
    let report = migrate_file_secrets(&dir).expect("boot migration");
    assert_eq!(report, Default::default(), "an emptied file reports zeros");
    assert_eq!(
        std::fs::read(dir.join("config.yaml")).expect("config bytes"),
        migrated,
        "the rerun never rewrites the document"
    );
    assert_eq!(
        store.list().expect("roster"),
        roster,
        "the store is untouched"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_env_hatch_skips_the_migration() {
    let dir = temp_data_dir("migrate-hatch");
    seed_full_document(&dir);
    let before = std::fs::read(dir.join("config.yaml")).expect("config bytes");

    // Under cargo's test environment the file backend is selected, so
    // the boot entry point must leave the document byte-for-byte alone.
    let report = migrate_file_secrets(&dir).expect("hatch runs");
    assert_eq!(report, Default::default(), "nothing to do under the hatch");
    let after = std::fs::read(dir.join("config.yaml")).expect("config bytes");
    assert_eq!(before, after, "the hatch never touches the document");

    let _ = std::fs::remove_dir_all(&dir);
}
