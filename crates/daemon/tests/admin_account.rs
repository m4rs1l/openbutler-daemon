#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Account and session stores, plus the sign-in lock: what `login` stands on.
//!
//! Fail-before: every rule here (salted hash and no plaintext on disk, the
//! username as part of the credential, a broken store admitting nobody, the
//! password floor, the device cap, expiry, revocation, the five-failure lock)
//! is pinned against a scratch data directory.

use std::path::PathBuf;
use std::sync::{Arc, Barrier};

use openbutler_daemon::auth::sessions::SESSION_TTL_MS;
use openbutler_daemon::auth::throttle::{MAX_SIGN_IN_FAILURES, SIGN_IN_LOCK_MS};
use openbutler_daemon::auth::{AdminAccount, AuthError, SessionStore, SignInGate};
use rusqlite::Connection;
use sha2::{Digest, Sha256};

fn scratch(tag: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("ob-account-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    base
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

// --- Account -----------------------------------------------------------------

#[test]
fn an_account_is_created_with_a_hash_and_no_plaintext() {
    let dir = scratch("create");
    let account = AdminAccount::new(&dir);

    assert!(!account.is_configured(), "a fresh directory has no account");
    let summary = account
        .create("owner", "correct horse battery")
        .expect("create");
    assert_eq!(summary.username, "owner");
    assert!(summary.created_at.ends_with('Z'), "the stamp is ISO");
    assert!(account.is_configured(), "the account is usable");

    let raw = std::fs::read_to_string(dir.join("admin.json")).expect("account file");
    assert!(
        raw.contains("$argon2id$"),
        "the record keeps a PHC string, not a bare hash"
    );
    assert!(
        !raw.contains("correct horse battery"),
        "the plaintext password must never be written to disk"
    );

    assert!(
        account.verify("owner", "correct horse battery").unwrap(),
        "the right password verifies"
    );
    assert!(
        !account.verify("owner", "wrong").unwrap(),
        "a wrong password does not"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_username_is_part_of_the_credential() {
    let dir = scratch("username");
    let account = AdminAccount::new(&dir);
    account
        .create("owner", "correct horse battery")
        .expect("create");

    assert!(
        !account
            .verify("someone-else", "correct horse battery")
            .unwrap(),
        "the right password under another username is not the account"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_second_create_is_refused_and_a_broken_store_stops_everything() {
    let dir = scratch("twice");
    let account = AdminAccount::new(&dir);
    account
        .create("owner", "correct horse battery")
        .expect("create");
    let error = account
        .create("second", "another password")
        .expect_err("a second account must be refused");
    assert!(
        error.to_string().contains("already exists"),
        "the refusal says why: {error}"
    );

    std::fs::write(dir.join("admin.json"), "{ not json").expect("break the store");
    assert!(!account.is_configured(), "a broken store is not an account");
    assert!(
        account.verify("owner", "correct horse battery").is_err(),
        "a broken store verifies as an error, never as an admit"
    );
    let error = account
        .create("owner", "correct horse battery")
        .expect_err("a broken store must not be silently replaced");
    assert!(
        matches!(error, AuthError::AccountNotJson { .. }),
        "the refusal names the file: {error}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_short_password_is_refused() {
    let dir = scratch("short");
    let account = AdminAccount::new(&dir);
    let error = account
        .create("owner", "short")
        .expect_err("a short password must be refused");
    assert_eq!(
        error.to_string(),
        "The password needs at least 8 characters."
    );
    assert!(!account.is_configured(), "nothing was written");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn changing_the_password_requires_the_current_one() {
    let dir = scratch("passwd");
    let account = AdminAccount::new(&dir);
    account
        .create("owner", "correct horse battery")
        .expect("create");

    let error = account
        .change_password("not it", "a new long password")
        .expect_err("the current password is required");
    assert_eq!(error.to_string(), "That is not the current admin password.");

    let now = chrono::Utc::now().timestamp_millis() as u64;
    let session = SessionStore::new(&dir).mint("laptop", now).expect("mint");
    account
        .change_password("correct horse battery", "a new long password")
        .expect("change");
    assert!(
        SessionStore::new(&dir)
            .verify(&session.token, now)
            .unwrap()
            .is_none(),
        "password change revokes every device session"
    );
    assert!(
        !account.verify("owner", "correct horse battery").unwrap(),
        "the old password stops working"
    );
    assert!(
        account.verify("owner", "a new long password").unwrap(),
        "the new one works"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// --- Sessions ----------------------------------------------------------------

#[test]
fn a_session_mints_verifies_and_revokes() {
    let dir = scratch("session");
    let store = SessionStore::new(&dir);
    let now = 1_700_000_000_000;

    let issued = store.mint("laptop", now).expect("mint");
    assert!(
        issued.token.starts_with("obt_"),
        "the token keeps its prefix"
    );
    assert_eq!(issued.expires_at_ms, now + SESSION_TTL_MS);
    assert_eq!(
        store.verify(&issued.token, now).unwrap().as_deref(),
        Some(issued.id.as_str()),
        "the token verifies and names its session"
    );
    assert_eq!(
        store.verify("obt_wrong", now).unwrap(),
        None,
        "a foreign token verifies as nothing"
    );

    let raw = std::fs::read(dir.join("state.db")).expect("store database");
    assert!(
        !raw.windows(issued.token.len())
            .any(|window| window == issued.token.as_bytes()),
        "the plaintext token must never be written to disk"
    );
    assert!(!dir.join("sessions.json").exists());

    assert_eq!(store.list(now).unwrap().len(), 1);
    assert!(store.revoke(&issued.id, now).unwrap(), "revoke finds it");
    assert_eq!(
        store.verify(&issued.token, now).unwrap(),
        None,
        "a revoked session stops verifying"
    );
    assert!(
        !store.revoke(&issued.id, now).unwrap(),
        "a second revoke finds nothing"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn legacy_json_sessions_are_imported_once() {
    let dir = scratch("session-legacy");
    let now = 1_700_000_000_000;
    let token = "obt_legacy_token";
    let salt = [7u8; 16];
    let mut hasher = Sha256::new();
    hasher.update(salt);
    hasher.update(token.as_bytes());
    let hash = hasher.finalize();
    std::fs::write(
        dir.join("sessions.json"),
        serde_json::json!({
            "version": 1,
            "sessions": [{
                "id": "legacy-device",
                "device": "legacy",
                "salt": hex(&salt),
                "hash": hex(&hash),
                "createdAtMs": now,
                "expiresAtMs": now + SESSION_TTL_MS,
                "lastSeenAtMs": now
            }]
        })
        .to_string(),
    )
    .unwrap();

    let store = SessionStore::new(&dir);
    assert_eq!(
        store.verify(token, now).unwrap().as_deref(),
        Some("legacy-device")
    );
    assert!(store.revoke("legacy-device", now).unwrap());
    assert_eq!(store.verify(token, now).unwrap(), None);

    let connection = Connection::open(dir.join("state.db")).unwrap();
    let migrated: String = connection
        .query_row(
            "SELECT value FROM openbutler_state WHERE key = 'device_sessions_migrated'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(migrated, "1");
    drop(connection);
    assert_eq!(
        SessionStore::new(&dir).verify(token, now).unwrap(),
        None,
        "a revoked legacy session must not be imported again"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn broken_legacy_json_fails_closed() {
    let dir = scratch("session-legacy-broken");
    std::fs::write(dir.join("sessions.json"), "{ not json").unwrap();
    let error = SessionStore::new(&dir)
        .verify("obt_any", 1_700_000_000_000)
        .expect_err("a broken legacy store must not admit");
    assert!(matches!(error, AuthError::SessionStoreNotJson { .. }));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn malformed_legacy_sessions_fail_closed() {
    let cases = [
        ("non-object", "[]"),
        ("missing-version", r#"{"sessions":[]}"#),
        ("unsupported-version", r#"{"version":2,"sessions":[]}"#),
        ("missing-record-field", r#"{"version":1,"sessions":[{}]}"#),
        (
            "invalid-hex",
            r#"{"version":1,"sessions":[{"id":"a","device":"d","salt":"zz","hash":"00","createdAtMs":1,"expiresAtMs":2,"lastSeenAtMs":1}]}"#,
        ),
    ];
    for (name, body) in cases {
        let dir = scratch(&format!("session-legacy-{name}"));
        std::fs::write(dir.join("sessions.json"), body).unwrap();
        assert!(
            SessionStore::new(&dir)
                .verify("obt_any", 1_700_000_000_000)
                .is_err(),
            "{name} must fail closed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn duplicate_legacy_ids_roll_back_the_whole_import() {
    let dir = scratch("session-legacy-duplicate");
    let record = serde_json::json!({
        "id": "duplicate",
        "device": "legacy",
        "salt": hex(&[1u8; 16]),
        "hash": hex(&[2u8; 32]),
        "createdAtMs": 1,
        "expiresAtMs": 2,
        "lastSeenAtMs": 1
    });
    std::fs::write(
        dir.join("sessions.json"),
        serde_json::json!({"version": 1, "sessions": [record.clone(), record]}).to_string(),
    )
    .unwrap();
    assert!(matches!(
        SessionStore::new(&dir).verify("obt_any", 1),
        Err(AuthError::SessionStoreDatabase { .. })
    ));
    let connection = Connection::open(dir.join("state.db")).unwrap();
    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM device_sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0, "a failed import must not leave a partial session");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn verification_details_and_revoke_all_cover_every_device() {
    let dir = scratch("session-revoke-all");
    let store = SessionStore::new(&dir);
    let now = 1_700_000_000_000;
    let laptop = store.mint("laptop", now).expect("laptop");
    let phone = store.mint("phone", now).expect("phone");

    let details = store
        .verify_details(&laptop.token, now)
        .expect("verify details")
        .expect("known token");
    assert_eq!(details.id, laptop.id);
    assert_eq!(details.expires_at_ms, now + SESSION_TTL_MS);

    store.revoke_all(now).expect("revoke all");
    assert!(store.list(now).expect("list").is_empty());
    assert_eq!(store.verify(&laptop.token, now).expect("verify"), None);
    assert_eq!(store.verify(&phone.token, now).expect("verify"), None);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_store_instances_preserve_mints_verifies_and_revokes() {
    let dir = scratch("session-concurrent");
    let now = 1_700_000_000_000;
    let barrier = Arc::new(Barrier::new(10));
    let mut workers = Vec::new();
    for index in 0..10 {
        let dir = dir.clone();
        let barrier = Arc::clone(&barrier);
        workers.push(std::thread::spawn(move || {
            let store = SessionStore::new(&dir);
            barrier.wait();
            store.mint(&format!("device-{index}"), now)
        }));
    }
    let issued: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().expect("mint worker").expect("mint"))
        .collect();
    let store = SessionStore::new(&dir);
    assert_eq!(store.list(now).expect("list").len(), 10);
    for session in &issued {
        assert_eq!(
            store
                .verify(&session.token, now)
                .expect("verify")
                .as_deref(),
            Some(session.id.as_str())
        );
    }

    let barrier = Arc::new(Barrier::new(20));
    let mut workers = Vec::new();
    for session in &issued {
        let verify_dir = dir.clone();
        let verify_barrier = Arc::clone(&barrier);
        let token = session.token.clone();
        workers.push(std::thread::spawn(move || {
            let store = SessionStore::new(&verify_dir);
            verify_barrier.wait();
            store.verify(&token, now).map(|_| ())
        }));
        let revoke_dir = dir.clone();
        let revoke_barrier = Arc::clone(&barrier);
        let id = session.id.clone();
        workers.push(std::thread::spawn(move || {
            let store = SessionStore::new(&revoke_dir);
            revoke_barrier.wait();
            store.revoke(&id, now).map(|_| ())
        }));
    }
    for worker in workers {
        worker
            .join()
            .expect("credential worker")
            .expect("credential operation");
    }
    assert!(store.list(now).expect("list after revoke").is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_refresh_and_revoke_never_resurrects_a_session() {
    let root = scratch("session-refresh-revoke");
    let now = 1_700_000_000_000;
    let refresh_at = now + 3_600_000;

    for trial in 0..200 {
        let dir = root.join(trial.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::new(&dir);
        let issued = store.mint("laptop", now).expect("mint");
        let barrier = Arc::new(Barrier::new(2));

        let verify_dir = dir.clone();
        let verify_barrier = Arc::clone(&barrier);
        let token = issued.token.clone();
        let verify = std::thread::spawn(move || {
            let store = SessionStore::new(&verify_dir);
            verify_barrier.wait();
            store.verify(&token, refresh_at)
        });

        let revoke_dir = dir.clone();
        let revoke_barrier = Arc::clone(&barrier);
        let id = issued.id.clone();
        let revoke = std::thread::spawn(move || {
            let store = SessionStore::new(&revoke_dir);
            revoke_barrier.wait();
            store.revoke(&id, now)
        });

        verify
            .join()
            .expect("refresh worker")
            .expect("refresh operation");
        revoke
            .join()
            .expect("revoke worker")
            .expect("revoke operation");
        assert_eq!(
            store
                .verify(&issued.token, refresh_at + 1)
                .expect("final verify"),
            None,
            "trial {trial}: a stale refresh must not restore a revoked session"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_expired_session_stops_verifying() {
    let dir = scratch("expiry");
    let store = SessionStore::new(&dir);
    let now = 1_700_000_000_000;

    let issued = store.mint("phone", now).expect("mint");
    let later = now + SESSION_TTL_MS;
    assert_eq!(
        store.verify(&issued.token, later).unwrap(),
        None,
        "a session is refused at its expiry instant"
    );
    assert!(
        store.list(later).unwrap().is_empty(),
        "an expired session is not listed"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_session_store_caps_the_account() {
    let dir = scratch("cap");
    let store = SessionStore::new(&dir);
    let now = 1_700_000_000_000;
    for index in 0..10 {
        store.mint(&format!("device-{index}"), now).expect("mint");
    }
    let error = store
        .mint("one-too-many", now)
        .expect_err("the eleventh device must be refused");
    assert!(
        error.to_string().contains("already has 10 devices"),
        "the refusal names the ceiling: {error}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// --- The lock ----------------------------------------------------------------

#[test]
fn the_lock_arms_after_five_failures_and_clears_on_success() {
    let gate = SignInGate::new();
    let now = 1_700_000_000_000;

    assert!(!gate.is_locked(now), "a fresh gate is open");
    for _ in 0..MAX_SIGN_IN_FAILURES {
        gate.record_failure(now);
    }
    assert!(gate.is_locked(now), "five failures shut the door");
    assert!(
        gate.is_locked(now + SIGN_IN_LOCK_MS - 1),
        "the door stays shut for the window"
    );
    assert!(
        !gate.is_locked(now + SIGN_IN_LOCK_MS),
        "the door reopens when the window ends"
    );

    gate.record_success();
    assert!(!gate.is_locked(now), "a success clears the armed lock");
    for _ in 0..(MAX_SIGN_IN_FAILURES - 1) {
        gate.record_failure(now);
    }
    assert!(!gate.is_locked(now), "four fresh failures do not lock");
    gate.record_failure(now);
    assert!(gate.is_locked(now), "the fifth does");
}
