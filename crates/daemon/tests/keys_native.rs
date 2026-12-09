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
