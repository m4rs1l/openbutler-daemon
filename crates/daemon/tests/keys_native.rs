//! The native backend against the real platform store. Windows-only:
//! the runner always has Credential Manager, so this file is the CI
//! judge for the native path; Linux and macOS compile the same code
//! and run the file/memory backends instead.
#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use openbutler_daemon::keys::{KeyStore, NativeStore, account};

#[test]
fn the_native_backend_answers_the_store_contract() {
    let mut store = NativeStore::new();
    let probe = account::provider_key("contract-probe", 0);

    assert_eq!(store.get(&probe).unwrap(), None);

    store.set(&probe, "sk-native").unwrap();
    assert_eq!(store.get(&probe).unwrap(), Some("sk-native".to_owned()));

    store.set(&probe, "sk-native-rotated").unwrap();
    assert_eq!(
        store.get(&probe).unwrap(),
        Some("sk-native-rotated".to_owned()),
        "set overwrites"
    );

    store.delete(&probe).unwrap();
    assert_eq!(store.get(&probe).unwrap(), None);
    store.delete(&probe).unwrap();
}

#[test]
fn the_native_backend_names_the_account_not_the_value_in_errors() {
    let mut store = NativeStore::new();
    let probe = account::provider_key("error-probe", 0);
    // A store that cannot open answers an error carrying the account's
    // context, never a value; the roster refusal is the one list gives.
    let error = store.list().expect_err("no enumeration");
    let text = error.to_string();
    assert!(text.contains("roster"), "{text}");
    assert!(
        !text.contains("sk-"),
        "no value ever appears in an error: {text}"
    );
    let _ = store.delete(&probe);
}

mod common;

use common::temp_data_dir;
use openbutler_daemon::agent::context::resolve_turn_context;
use openbutler_daemon::dispatch::Host;
use openbutler_protocol::session::SessionMeta;
use serde_json::json;

#[test]
fn the_turn_context_reads_the_key_from_the_store_not_the_file() {
    let dir = temp_data_dir("ctx-store-source");
    openbutler_daemon::keys::force_backend_for_tests(openbutler_daemon::keys::BackendKind::Native);
    // The file carries a key the native store does not: after the
    // switch the context must answer None - config.yaml is no longer
    // the read source (Review Focus: the store is the authority).
    // A leaked probe key from an earlier aborted run would make
    // the store read succeed; start from a known-empty slot.
    let _ = NativeStore::new().delete(&account::provider_key("ctx-provider", 0));
    let mut file = openbutler_daemon::keys::FileStore::new(&dir);
    file.set(&account::provider_key("ctx-provider", 0), "sk-from-file")
        .unwrap();

    let host = Host::new();
    host.reload_settings(&dir).expect("boot load");
    let meta: SessionMeta = serde_json::from_value(json!({
        "version": 1,
        "id": "ses-CTXTEST01",
        "title": "Chat",
        "createdAt": "2026-11-17T20:00:00.000Z",
        "updatedAt": "2026-11-17T20:00:00.000Z",
        "providerId": "ctx-provider",
        "modelId": "test-model",
    }))
    .expect("meta fixture");

    // No store key: resolution fails with the configured-key
    // sentence instead of a keyless turn (the file copy does not
    // count — the store is the only read source).
    let error = match resolve_turn_context(&host, &dir, &meta) {
        Ok(_) => panic!("a missing store key must refuse"),
        Err(error) => error,
    };
    assert!(
        error.contains("No API key is configured for `ctx-provider`"),
        "{error}"
    );

    // The native store IS: seed it and the context sees that value.
    let mut native = NativeStore::new();
    native
        .set(&account::provider_key("ctx-provider", 0), "sk-from-store")
        .unwrap();
    let context = resolve_turn_context(&host, &dir, &meta).expect("context");
    assert_eq!(
        context.provider_api_key.as_deref(),
        Some("sk-from-store"),
        "the credential store is the source"
    );
    native
        .delete(&account::provider_key("ctx-provider", 0))
        .unwrap();

    let _ = std::fs::remove_dir_all(&dir);
}
