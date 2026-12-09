//! The credential store contract: the same six behaviours against both
//! shipped backends, plus the account vocabulary and the file format
//! the migration reads.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::temp_data_dir;
use openbutler_daemon::keys::{KeyStore, MemoryStore, account};

/// The contract every backend answers, run against each one.
fn contract(store: &mut dyn KeyStore) {
    assert_eq!(store.get(&account::team_ticket()).unwrap(), None);

    store
        .set(&account::provider_key("acme", 0), "sk-first")
        .unwrap();
    assert_eq!(
        store.get(&account::provider_key("acme", 0)).unwrap(),
        Some("sk-first".to_owned())
    );

    store
        .set(&account::provider_key("acme", 0), "sk-rotated")
        .unwrap();
    assert_eq!(
        store.get(&account::provider_key("acme", 0)).unwrap(),
        Some("sk-rotated".to_owned()),
        "set overwrites"
    );

    assert_eq!(store.get(&account::provider_key("ghost", 0)).unwrap(), None);

    store.set(&account::team_ticket(), "ticket-1").unwrap();
    assert_eq!(
        store.get(&account::team_ticket()).unwrap(),
        Some("ticket-1".to_owned())
    );

    let listed = store.list().unwrap();
    assert_eq!(
        listed,
        vec![account::provider_key("acme", 0), account::team_ticket(),],
        "list answers every account, lexicographically ordered"
    );

    store.delete(&account::provider_key("acme", 0)).unwrap();
    assert_eq!(store.get(&account::provider_key("acme", 0)).unwrap(), None);
    store.delete(&account::provider_key("acme", 0)).unwrap();
    store.delete(&account::team_ticket()).unwrap();
    assert!(store.list().unwrap().is_empty());
}

#[test]
fn the_file_backend_answers_the_contract() {
    let dir = temp_data_dir("keys-file-contract");
    let mut store = openbutler_daemon::keys::FileStore::new(&dir);
    contract(&mut store);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_memory_backend_answers_the_contract() {
    contract(&mut MemoryStore::new());
}

#[test]
fn provider_key_accounts_are_deterministic() {
    assert_eq!(account::provider_key("acme", 0), "provider:acme:key:0");
    assert_eq!(account::provider_key("acme", 12), "provider:acme:key:12");
    assert_eq!(account::team_ticket(), "team-ticket");
    assert_eq!(account::modal_token_id(), "modal:token-id");
    assert_eq!(account::modal_token_secret(), "modal:token-secret");
    assert_eq!(
        account::provider_parts("provider:acme:key:3"),
        Some(("acme".to_owned(), 3))
    );
    assert_eq!(account::provider_parts("team-ticket"), None);
    assert_eq!(account::provider_parts("provider:acme:key:x"), None);
}

#[test]
fn the_file_backend_lands_in_the_secrets_document() {
    let dir = temp_data_dir("keys-file-document");
    let mut store = openbutler_daemon::keys::FileStore::new(&dir);
    store
        .set(&account::provider_key("acme", 0), "sk-landed")
        .unwrap();
    store.set(&account::team_ticket(), "ticket-landed").unwrap();

    // The same document the daemon parses: no other file carries it.
    let secrets = openbutler_daemon::settings::load_secrets(&dir).expect("secrets parse");
    assert_eq!(
        secrets
            .providers
            .get("acme")
            .map(|provider| provider.keys.clone()),
        Some(vec!["sk-landed".to_owned()])
    );
    assert_eq!(secrets.team_ticket.as_deref(), Some("ticket-landed"));
    let text = std::fs::read_to_string(dir.join("config.yaml")).expect("config.yaml");
    assert!(
        text.contains("sk-landed"),
        "the value lives in the file: {text}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_slot_beyond_the_dense_frontier_is_refused() {
    let dir = temp_data_dir("keys-file-gap");
    let mut store = openbutler_daemon::keys::FileStore::new(&dir);
    let error = store
        .set(&account::provider_key("acme", 2), "sk-gap")
        .expect_err("a gap is not a slot");
    assert!(error.to_string().contains("gap"), "{error}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_env_hatch_selects_the_file_backend() {
    // The child leg: spawned with the marker and the hatch, the
    // selection must answer File even on a platform with a native
    // store available.
    if std::env::var_os("OB_KEYS_HATCH_CHILD").is_some() {
        assert_eq!(
            openbutler_daemon::keys::backend_kind(),
            openbutler_daemon::keys::BackendKind::File,
            "the hatch picks the file backend"
        );
        return;
    }

    let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .arg("the_env_hatch_selects_the_file_backend")
        .arg("--exact")
        .arg("--nocapture")
        .env("OPENBUTLER_KEYS_BACKEND", "file")
        .env("OB_KEYS_HATCH_CHILD", "1")
        .status()
        .expect("spawn the child");
    assert!(status.success(), "the child must prove the hatch");
}
