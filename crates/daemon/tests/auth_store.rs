#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Account and session stores, plus the sign-in lock: what `login` stands on.
//!
//! Fail-before: every rule here (salted hash and no plaintext on disk, the
//! username as part of the credential, a broken store admitting nobody, the
//! password floor, the device cap, expiry, revocation, the five-failure lock)
//! is pinned against a scratch data directory.

use std::path::PathBuf;
use std::sync::{Arc, Barrier};

use argon2::password_hash::PasswordHasher;
use openbutler_daemon::auth::SESSION_TTL_MS;
use openbutler_daemon::auth::throttle::{MAX_SIGN_IN_FAILURES, SIGN_IN_LOCK_MS};
use openbutler_daemon::auth::{
    AuthError, AuthService, LoginFailure, SessionStore, SignInGate, UserStore,
};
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

/// The account id pure session tests mint under (no store involved).
const TEST_USER: &str = "usr-TEST00001";

/// The account row `TEST_USER` names: verification reads the account's
/// state now, so a pure session fixture carries a live account too.
fn ensure_test_user(dir: &std::path::Path) {
    let connection = Connection::open(dir.join("openbutler.db")).expect("database");
    connection
        .execute(
            "INSERT OR IGNORE INTO users
             (id, username, password_hash, role, enabled, created_at, updated_at)
             VALUES (?1, 'fixture', 'placeholder-not-a-verifier', 'member', 1,
                     '2026-12-02T00:00:00.000Z', '2026-12-02T00:00:00.000Z')",
            [TEST_USER],
        )
        .expect("the fixture account row");
    drop(connection);
}

// --- Account -----------------------------------------------------------------

#[test]
fn an_account_is_created_with_a_hash_and_no_plaintext() {
    let dir = scratch("create");
    let account = UserStore::new(&dir);

    assert!(!account.is_configured(), "a fresh directory has no account");
    let summary = account
        .create("owner", "correct horse battery")
        .expect("create");
    assert_eq!(summary.username, "owner");
    assert!(summary.created_at.ends_with('Z'), "the stamp is ISO");
    assert!(account.is_configured(), "the account is usable");

    assert!(
        !dir.join("admin.json").exists(),
        "the store is rows now; a file is only read once, for import"
    );
    let connection = Connection::open(dir.join("openbutler.db")).expect("database");
    let hash: String = connection
        .query_row(
            "SELECT password_hash FROM users WHERE username = 'owner'",
            [],
            |row| row.get(0),
        )
        .expect("the row exists");
    drop(connection);
    assert!(
        hash.contains("$argon2id$"),
        "the row keeps a PHC string, not a bare hash"
    );
    assert!(
        !hash.contains("correct horse battery"),
        "the plaintext password must never be written to disk"
    );

    assert!(
        account
            .verify("owner", "correct horse battery")
            .unwrap()
            .is_some(),
        "the right password verifies"
    );
    assert!(
        account.verify("owner", "wrong").unwrap().is_none(),
        "a wrong password does not"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_username_is_part_of_the_credential() {
    let dir = scratch("username");
    let account = UserStore::new(&dir);
    account
        .create("owner", "correct horse battery")
        .expect("create");

    assert!(
        account
            .verify("someone-else", "correct horse battery")
            .unwrap()
            .is_none(),
        "the right password under another username is not the account"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_second_create_is_refused() {
    let dir = scratch("twice");
    let account = UserStore::new(&dir);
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

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_broken_legacy_account_file_stops_everything_before_the_import() {
    // Fail closed while the file is still the source of truth: a store that
    // cannot be read admits nobody and is never silently replaced. Once an
    // account exists the file is not the store anymore (the import renames
    // it away), so this shape matters only before the first row exists.
    let dir = scratch("broken-account");
    std::fs::write(dir.join("admin.json"), "{ not json").expect("break the store");
    let account = UserStore::new(&dir);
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
    let account = UserStore::new(&dir);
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
    let account = UserStore::new(&dir);
    account
        .create("owner", "correct horse battery")
        .expect("create");
    let user_id = account
        .verify("owner", "correct horse battery")
        .unwrap()
        .expect("the account id");

    let error = account
        .change_password(&user_id, "not it", "a new long password")
        .expect_err("the current password is required");
    assert_eq!(error.to_string(), "That is not the current admin password.");

    let now = chrono::Utc::now().timestamp_millis() as u64;
    let session = SessionStore::new(&dir)
        .mint(&user_id, "laptop", now)
        .expect("mint");
    account
        .change_password(&user_id, "correct horse battery", "a new long password")
        .expect("change");
    assert!(
        SessionStore::new(&dir)
            .verify(&session.token, now)
            .unwrap()
            .is_none(),
        "password change revokes every device session"
    );
    assert!(
        account
            .verify("owner", "correct horse battery")
            .unwrap()
            .is_none(),
        "the old password stops working"
    );
    assert!(
        account
            .verify("owner", "a new long password")
            .unwrap()
            .is_some(),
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

    let issued = store.mint(TEST_USER, "laptop", now).expect("mint");
    assert!(
        issued.token.starts_with("obt_"),
        "the token keeps its prefix"
    );
    assert_eq!(issued.expires_at_ms, now + SESSION_TTL_MS);
    ensure_test_user(&dir);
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

    let raw = std::fs::read(dir.join("openbutler.db")).expect("store database");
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

    let connection = Connection::open(dir.join("openbutler.db")).unwrap();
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
    let connection = Connection::open(dir.join("openbutler.db")).unwrap();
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
    let laptop = store.mint(TEST_USER, "laptop", now).expect("laptop");
    let phone = store.mint(TEST_USER, "phone", now).expect("phone");
    ensure_test_user(&dir);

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
            store.mint(TEST_USER, &format!("device-{index}"), now)
        }));
    }
    let issued: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().expect("mint worker").expect("mint"))
        .collect();
    let store = SessionStore::new(&dir);
    assert_eq!(store.list(now).expect("list").len(), 10);
    ensure_test_user(&dir);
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
        let issued = store.mint(TEST_USER, "laptop", now).expect("mint");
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

    let issued = store.mint(TEST_USER, "phone", now).expect("mint");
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
        store
            .mint(TEST_USER, &format!("device-{index}"), now)
            .expect("mint");
    }
    let error = store
        .mint(TEST_USER, "one-too-many", now)
        .expect_err("the eleventh device must be refused");
    assert!(
        error.to_string().contains("already has 10 devices"),
        "the refusal names the ceiling: {error}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// --- The lock ----------------------------------------------------------------

#[test]
fn the_lock_arms_after_five_failures_on_one_identity_and_expires_on_time() {
    let gate = SignInGate::new();
    let now = 1_700_000_000_000;

    assert!(!gate.is_locked("alice", now), "a fresh gate is open");
    for _ in 0..MAX_SIGN_IN_FAILURES {
        gate.try_begin("alice", now).expect("permit").failure();
    }
    assert!(
        gate.is_locked("alice", now),
        "five failures shut alice's door"
    );
    assert!(
        gate.is_locked("alice", now + SIGN_IN_LOCK_MS - 1),
        "the door stays shut for the window"
    );
    assert!(
        !gate.is_locked("alice", now + SIGN_IN_LOCK_MS),
        "the door reopens when the window ends"
    );

    // Another identity's success leaves alice's history alone; after
    // the window her own counter starts fresh.
    gate.try_begin("bob", now).expect("permit").success();
    assert!(
        gate.is_locked("alice", now + SIGN_IN_LOCK_MS - 1),
        "bob's success never reopens alice's door"
    );
    let later = now + SIGN_IN_LOCK_MS;
    for _ in 0..(MAX_SIGN_IN_FAILURES - 1) {
        gate.try_begin("alice", later).expect("permit").failure();
    }
    assert!(
        !gate.is_locked("alice", later),
        "four fresh failures do not lock"
    );
    gate.try_begin("alice", later).expect("permit").failure();
    assert!(gate.is_locked("alice", later), "the fifth does");
}

// --- Per-identity admission ---------------------------------------------------

/// Five failures on one account shut only that account's door: the lock
/// is the identity's, never the host's.
#[tokio::test]
async fn failures_on_one_account_do_not_lock_another() {
    let dir = scratch("lock-identity");
    let accounts = UserStore::new(&dir);
    accounts
        .create("alice", "correct horse battery")
        .expect("alice");
    accounts
        .add("bob", "another adequately long password", "member")
        .expect("bob");
    let auth = AuthService::new(dir.clone(), SignInGate::new());

    for _ in 0..MAX_SIGN_IN_FAILURES {
        let result = auth.login("alice", "wrong password", "test").await;
        assert!(
            matches!(result, Err(LoginFailure::Failed)),
            "a wrong password fails: {result:?}"
        );
    }
    let locked = auth.login("alice", "correct horse battery", "test").await;
    assert!(
        matches!(locked, Err(LoginFailure::Throttled)),
        "alice is locked out: {locked:?}"
    );
    let bob = auth
        .login("bob", "another adequately long password", "test")
        .await;
    assert!(bob.is_ok(), "bob must not inherit alice's lock: {bob:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A successful sign-in clears only its own account's failure count:
/// another account's near-lock survives it.
#[tokio::test]
async fn a_success_does_not_clear_another_accounts_failures() {
    let dir = scratch("lock-success");
    let accounts = UserStore::new(&dir);
    accounts
        .create("alice", "correct horse battery")
        .expect("alice");
    accounts
        .add("bob", "another adequately long password", "member")
        .expect("bob");
    let auth = AuthService::new(dir.clone(), SignInGate::new());

    for _ in 0..MAX_SIGN_IN_FAILURES - 1 {
        let result = auth.login("alice", "wrong password", "test").await;
        assert!(
            matches!(result, Err(LoginFailure::Failed)),
            "a wrong password fails: {result:?}"
        );
    }
    auth.login("bob", "another adequately long password", "test")
        .await
        .expect("bob signs in");
    // The fifth failure still lands on alice's own counter.
    let fifth = auth.login("alice", "wrong password", "test").await;
    assert!(
        matches!(fifth, Err(LoginFailure::Failed)),
        "the fifth failure lands: {fifth:?}"
    );
    let locked = auth.login("alice", "correct horse battery", "test").await;
    assert!(
        matches!(locked, Err(LoginFailure::Throttled)),
        "alice's counter survived bob's success: {locked:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// --- The multi-account foundation ---------------------------------------

/// A legacy `admin.json` with a real verifier for the test password: the
/// import must keep the PHC record verbatim, so the same password still
/// signs in after the migration.
fn legacy_admin_json() -> String {
    serde_json::json!({
        "version": 1,
        "username": "owner",
        "hash": argon2::Argon2::default()
            .hash_password(b"correct horse battery")
            .expect("hash")
            .to_string(),
        "createdAt": "2026-01-01T00:00:00.000Z",
        "updatedAt": "2026-01-01T00:00:00.000Z"
    })
    .to_string()
}

#[test]
fn a_legacy_admin_json_imports_once_with_its_verifier_intact() {
    // The upgrade path: a pre-multi-account install has admin.json and no
    // users row. The first store operation imports the record verbatim
    // (same PHC verifier, same password), renames the file out of the way,
    // and a later operation can never import it twice.
    let dir = scratch("import");
    std::fs::write(dir.join("admin.json"), legacy_admin_json()).expect("write the legacy file");

    let store = UserStore::new(&dir);
    let id = store
        .verify("owner", "correct horse battery")
        .expect("verify runs")
        .expect("the imported account admits its password");
    assert!(id.starts_with("usr-"), "the imported account has a usr id");
    assert!(
        !dir.join("admin.json").exists(),
        "the import renames the file away"
    );
    assert!(
        dir.join("admin.json.migrated").exists(),
        "the old record is kept as evidence"
    );

    let connection = Connection::open(dir.join("openbutler.db")).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM users", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1, "the import runs exactly once");
    drop(connection);

    // A second operation imports nothing and keeps admitting the same id.
    assert_eq!(
        store
            .verify("owner", "correct horse battery")
            .unwrap()
            .as_deref(),
        Some(id.as_str())
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pre_account_device_sessions_are_tied_to_the_single_admin() {
    // A device session minted before accounts existed carries no user; the
    // first store operation ties it to the only account that could have
    // minted it, so the gate can attribute it instead of denying forever.
    let dir = scratch("backfill");
    std::fs::write(dir.join("admin.json"), legacy_admin_json()).expect("write the legacy file");
    SessionStore::new(&dir)
        .mint("", "old-laptop", 1_700_000_000_000)
        .expect("pre-account mint");

    let store = UserStore::new(&dir);
    let imported = store
        .verify("owner", "correct horse battery")
        .expect("verify runs")
        .expect("the imported admin");

    let connection = Connection::open(dir.join("openbutler.db")).unwrap();
    let tied: String = connection
        .query_row("SELECT user_id FROM device_sessions", [], |row| row.get(0))
        .unwrap();
    drop(connection);
    assert_eq!(
        tied, imported,
        "the pre-account session belongs to the only account"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_role_seeds_match_the_capability_catalog() {
    // Roles are data, so their content is pinned here: admin holds every
    // declared key (the seed is generated from the catalog), member holds
    // exactly the approved five — no more, no less.
    let dir = scratch("role-seeds");
    let store = UserStore::new(&dir);
    store
        .create("owner", "correct horse battery")
        .expect("any store op opens the schema");

    let connection = Connection::open(dir.join("openbutler.db")).unwrap();
    let keys = |role: &str| -> Vec<String> {
        let mut names: Vec<String> = connection
            .prepare("SELECT capability FROM role_capabilities WHERE role = ?1 ORDER BY capability")
            .unwrap()
            .query_map([role], |row| row.get(0))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        names.sort();
        names
    };
    let mut admin = keys("admin");
    admin.sort();
    let mut expected_admin: Vec<String> = openbutler_protocol::Capability::ALL
        .iter()
        .map(|key| key.as_str().to_owned())
        .collect();
    expected_admin.sort();
    assert_eq!(
        admin, expected_admin,
        "admin holds every declared capability key"
    );

    let mut expected_member: Vec<String> = [
        "sessions.read",
        "sessions.write",
        "catalog.read",
        "status.read",
        "notifications",
        // Every account signs out of its own sessions (`auth.logout`).
        "self",
    ]
    .iter()
    .map(|key| (*key).to_owned())
    .collect();
    expected_member.sort();
    assert_eq!(
        keys("member"),
        expected_member,
        "member holds exactly the approved set, identity included"
    );
    drop(connection);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_last_admin_removal_rule_lives_below_the_wire() {
    // Over the wire the requester is always the acting account: naming
    // yourself is refused first (SelfRemoval), and removing another admin
    // proves a second one exists - so LastAdminRemoval needs a requester
    // id that is not an admin row, which no client can supply. The defense
    // belongs in the store, where the counter answers for every caller.
    let dir = scratch("last-admin-removal");
    let store = UserStore::new(&dir);
    store
        .create("owner", "correct horse battery")
        .expect("create");
    assert!(matches!(
        store.remove("usr-REQUESTER1", "owner"),
        Err(AuthError::LastAdminRemoval)
    ));
    // The wire path from this same row: the requester naming itself.
    let admin_id = store
        .verify("owner", "correct horse battery")
        .unwrap()
        .expect("the admin account");
    assert!(matches!(
        store.remove(&admin_id, "owner"),
        Err(AuthError::SelfRemoval)
    ));
    assert_eq!(store.list().unwrap().len(), 1, "the admin stands");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_last_admin_disable_rule_counts_enabled_admins() {
    // disable() carries no requester argument: with a single enabled admin
    // the refusal fires from every caller, wire or store.
    let dir = scratch("last-admin-disable");
    let store = UserStore::new(&dir);
    store
        .create("owner", "correct horse battery")
        .expect("create");
    assert!(matches!(
        store.disable("owner"),
        Err(AuthError::LastAdminDisable)
    ));
    assert!(
        store.list().unwrap()[0].enabled,
        "the refusal left the admin standing"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn no_account_is_a_named_error_but_an_unknown_username_is_not() {
    // The wire distinguishes "this host has no account yet" from "wrong
    // credentials"; the row store keeps both meanings intact.
    let dir = scratch("no-account");
    let store = UserStore::new(&dir);
    assert!(matches!(
        store.verify("owner", "correct horse battery"),
        Err(AuthError::NoAccount)
    ));

    store
        .create("owner", "correct horse battery")
        .expect("create");
    assert_eq!(
        store.verify("ghost", "correct horse battery").unwrap(),
        None,
        "an unknown username is a mismatch, not an error"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
