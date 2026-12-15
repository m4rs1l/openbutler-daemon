//! The user accounts: rows in `openbutler.db`, roles as data.
//!
//! The file store this replaces (`admin.json`, one admin, verifier in JSON)
//! imports here exactly once with its argon2id PHC record untouched — the
//! same hash, the same messages — and from then on this table is the only
//! identity truth: sign-in verifies against it, device sessions carry the
//! user id they were minted for, and roles resolve through
//! `role_capabilities` as plain rows (a new role is data, never code).
//!
//! Every method funnels through one open that runs the import and the
//! pre-account session backfill first, so no sign-in can race past its own
//! account, and a broken `admin.json` keeps failing closed with the file
//! store's exact wording instead of reading as "no account yet".

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use openbutler_protocol::constants::{MAX_PASSWORD_LENGTH, MAX_USERNAME_LENGTH};
use openbutler_protocol::envelope::js_length;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;

use super::device_sessions::SessionStore;
use crate::auth::{AuthError, creation_stamp, now_ms};
use crate::ledger;

/// The shortest password the host accepts, in JS string length units.
pub const MIN_PASSWORD_LENGTH: usize = 8;

/// The public face of an account: what the host may print about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountSummary {
    /// The account's `usr-` id.
    pub id: String,
    /// The account's username.
    pub username: String,
    /// When the account was created (millisecond, `Z`).
    pub created_at: String,
}

/// One directory row of `user.list`: everything public, no verifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRow {
    /// The account's `usr-` id.
    pub id: String,
    /// The account's username.
    pub username: String,
    /// `admin` or `member`.
    pub role: String,
    /// Whether the account may sign in.
    pub enabled: bool,
    /// When the account was created (millisecond, `Z`).
    pub created_at: String,
}

/// The user store. Every method is safe to call on a fresh data
/// directory: the answers are "no account", never a panic.
pub struct UserStore {
    data_dir: PathBuf,
}

impl UserStore {
    /// The store lives beside the rest of the data directory.
    pub fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_owned(),
        }
    }

    /// Whether a usable account exists. Fail closed: a broken store or an
    /// unreadable database answers `false`, never "configured".
    pub fn is_configured(&self) -> bool {
        self.count().is_ok_and(|count| count > 0)
    }

    /// The primary admin's public summary, or [`AuthError::NoAccount`].
    pub fn summary(&self) -> Result<AccountSummary, AuthError> {
        let connection = self.open()?;
        let row = connection
            .query_row(
                "SELECT id, username, created_at FROM users WHERE role = 'admin'
                 ORDER BY created_at, id LIMIT 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(db_error)?;
        row.map(|(id, username, created_at)| AccountSummary {
            id,
            username,
            created_at,
        })
        .ok_or(AuthError::NoAccount)
    }

    /// Creates the first account, always an admin. Refuses an existing one
    /// (add users later through user management) and a store that cannot be
    /// read, so a broken `admin.json` is fixed or deleted — never replaced.
    pub fn create(&self, username: &str, password: &str) -> Result<AccountSummary, AuthError> {
        let username = username.trim();
        if !(1..=MAX_USERNAME_LENGTH).contains(&js_length(username)) {
            return Err(AuthError::AccountUsernameInvalid);
        }
        if js_length(password) < MIN_PASSWORD_LENGTH {
            return Err(AuthError::PasswordTooShort);
        }
        if js_length(password) > MAX_PASSWORD_LENGTH {
            return Err(AuthError::PasswordTooLong);
        }
        let connection = self.open()?;
        if self.count_on(&connection)? > 0 {
            return Err(AuthError::AccountExists);
        }
        let hash = hash_password(password)?;
        let created_at = creation_stamp();
        let id = crate::id::USER.mint();
        connection
            .execute(
                "INSERT INTO users
                 (id, username, password_hash, role, enabled, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'admin', 1, ?4, ?5)",
                params![id, username, hash, created_at, created_at],
            )
            .map_err(db_error)?;
        Ok(AccountSummary {
            id,
            username: username.to_owned(),
            created_at,
        })
    }

    /// Whether the directory holds no account yet — the bootstrap
    /// question `user.add` asks before it picks the first row's role.
    pub fn is_empty(&self) -> Result<bool, AuthError> {
        let connection = self.open()?;
        Ok(self.count_on(&connection)? == 0)
    }

    /// Whether `username` + `password` names an enabled account — and its
    /// id, which every later decision (session mint, audit, ownership)
    /// hangs from.
    ///
    /// The verifier always runs, even for an unknown username: an absent
    /// name costs exactly what a present one costs, or the latency becomes
    /// a username oracle. An empty store is [`AuthError::NoAccount`],
    /// never a plain mismatch — that distinction is part of the wire.
    pub fn verify(&self, username: &str, password: &str) -> Result<Option<String>, AuthError> {
        let connection = self.open()?;
        if self.count_on(&connection)? == 0 {
            return Err(AuthError::NoAccount);
        }
        let row = connection
            .query_row(
                "SELECT id, password_hash, enabled FROM users WHERE username = ?1",
                [username],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(db_error)?;
        let Some((id, hash, enabled)) = row else {
            // Unknown username: burn an equivalent argon2 against a stored
            // verifier, so the timing answer does not leak existence.
            if let Some(decoy) = stored_hash(&connection)? {
                let _ = verify_hash(password, &decoy);
            }
            return Ok(None);
        };
        if !verify_hash(password, &hash)? {
            return Ok(None);
        }
        if enabled == 0 {
            return Ok(None);
        }
        Ok(Some(id))
    }

    /// Changes the password of the single account, requiring the current
    /// one; every device session is revoked before the new verifier is
    /// committed. With several accounts the form is ambiguous and refuses.
    /// Changes one account's password — the caller's own, identified by
    /// `user_id`, so a multi-account store changes exactly that row and
    /// revokes only that account's device sessions.
    pub fn change_password(
        &self,
        user_id: &str,
        current: &str,
        next: &str,
    ) -> Result<(), AuthError> {
        let connection = self.open()?;
        if self.count_on(&connection)? == 0 {
            return Err(AuthError::NoAccount);
        }
        if js_length(next) < MIN_PASSWORD_LENGTH {
            return Err(AuthError::PasswordTooShort);
        }
        if js_length(next) > MAX_PASSWORD_LENGTH {
            return Err(AuthError::PasswordTooLong);
        }
        let hash: String = connection
            .query_row(
                "SELECT password_hash FROM users WHERE id = ?1",
                [user_id],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        if !verify_hash(current, &hash)? {
            return Err(AuthError::WrongPassword);
        }
        SessionStore::new(&self.data_dir).revoke_user(user_id, now_ms())?;
        connection
            .execute(
                "UPDATE users SET password_hash = ?1, updated_at = ?2 WHERE id = ?3",
                params![hash_password(next)?, creation_stamp(), user_id],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// One open for every method: schema first, then the one-time account
    /// import and the pre-account session backfill — so an auth decision
    /// always sees the complete store.
    fn open(&self) -> Result<Connection, AuthError> {
        let connection = ledger::open_writable(&self.data_dir)
            .map_err(|error| AuthError::Io(std::io::Error::other(error.to_string())))?;
        self.import_admin_json(&connection)?;
        self.backfill_session_users(&connection)?;
        Ok(connection)
    }

    /// Imports `admin.json` into `users`, exactly once. Insert first and
    /// rename second: a crash between them leaves a row and a file, and the
    /// next open skips (users non-empty) — the import can never run twice.
    fn import_admin_json(&self, connection: &Connection) -> Result<(), AuthError> {
        if self.count_on(connection)? > 0 {
            return Ok(());
        }
        let path = self.data_dir.join("admin.json");
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(AuthError::Io(error)),
        };
        let path_text = path.display().to_string();
        let parsed: Value = serde_json::from_str(&raw).map_err(|_| AuthError::AccountNotJson {
            path: path_text.clone(),
        })?;
        let object = parsed
            .as_object()
            .ok_or_else(|| AuthError::AccountNotObject {
                path: path_text.clone(),
            })?;
        let field = |name: &'static str| -> Result<String, AuthError> {
            object
                .get(name)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or(AuthError::AccountMissingField {
                    path: path_text.clone(),
                    field: name,
                })
        };
        let username = field("username")?;
        let hash = field("hash")?;
        let created_at = field("createdAt")?;
        let updated_at = field("updatedAt")?;
        if username.is_empty() || hash.is_empty() {
            return Err(AuthError::AccountMalformed { path: path_text });
        }
        let id = crate::id::USER.mint();
        connection
            .execute(
                "INSERT INTO users
                 (id, username, password_hash, role, enabled, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'admin', 1, ?4, ?5)",
                params![id, username, hash, created_at, updated_at],
            )
            .map_err(db_error)?;
        let migrated = self.data_dir.join("admin.json.migrated");
        fs::rename(&path, &migrated).map_err(AuthError::Io)?;
        Ok(())
    }

    /// Device sessions minted before accounts existed belong to the only
    /// account that could have minted them. Runs after the import; with no
    /// admin yet there is nobody to tie to, and the rows stay unowned
    /// (denied by the gate until an admin exists to claim them).
    fn backfill_session_users(&self, connection: &Connection) -> Result<(), AuthError> {
        let admin = connection
            .query_row(
                "SELECT id FROM users WHERE role = 'admin'
                 ORDER BY created_at, id LIMIT 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(db_error)?;
        let Some(admin) = admin else {
            return Ok(());
        };
        connection
            .execute(
                "UPDATE device_sessions SET user_id = ?1 WHERE user_id = ''",
                [admin],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// The role and capability keys behind a user id — what admission
    /// hands the dispatch gate. An unknown or disabled account answers
    /// empty (deny by default), and an empty id (the host pipe) answers
    /// empty too: the pipe skips the gate by identity, never by keys.
    pub fn role_and_capabilities(&self, user_id: &str) -> Result<(String, Vec<String>), AuthError> {
        if user_id.is_empty() {
            return Ok((String::new(), Vec::new()));
        }
        let connection = self.open()?;
        let role: Option<String> = connection
            .query_row(
                "SELECT role FROM users WHERE id = ?1 AND enabled = 1",
                [user_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?;
        let Some(role) = role else {
            return Ok((String::new(), Vec::new()));
        };
        let mut statement = connection
            .prepare("SELECT capability FROM role_capabilities WHERE role = ?1")
            .map_err(db_error)?;
        let capabilities: Vec<String> = statement
            .query_map([&role], |row| row.get(0))
            .map_err(db_error)?
            .filter_map(Result::ok)
            .collect();
        Ok((role, capabilities))
    }

    /// The account's seed axes: each axis independently nullable —
    /// an absent axis inherits the host seed at resolution. A row
    /// written before the axes existed (only the legacy
    /// `approval_mode` column speaking) maps through the same
    /// legacy table the settings load uses, so its behaviour is
    /// preserved exactly; once any axis column speaks, the legacy
    /// column is superseded. An unknown or empty account answers
    /// the empty seed.
    pub fn policy_seed(&self, user_id: &str) -> Result<crate::settings::PolicySeed, AuthError> {
        if user_id.is_empty() {
            return Ok(crate::settings::PolicySeed::default());
        }
        let connection = self.open()?;
        type StoredSeedRow = (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let stored: Option<StoredSeedRow> = connection
            .query_row(
                "SELECT sandbox_mode, approval_policy, approvals_reviewer, approval_mode
                 FROM users WHERE id = ?1",
                [user_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(db_error)?;
        let Some((sandbox, policy, reviewer, legacy)) = stored else {
            return Ok(crate::settings::PolicySeed::default());
        };
        let seed = crate::settings::PolicySeed {
            sandbox_mode: sandbox.and_then(|text| crate::settings::SandboxMode::parse(&text)),
            approval_policy: policy.and_then(|text| decode_approval_policy(&text)),
            approvals_reviewer: reviewer
                .and_then(|text| crate::settings::ApprovalsReviewer::parse(&text)),
        };
        if seed.is_empty()
            && let Some(triple) =
                legacy.and_then(|text| crate::settings::PolicyTriple::from_legacy(&text))
        {
            return Ok(crate::settings::PolicySeed {
                sandbox_mode: Some(triple.sandbox_mode),
                approval_policy: Some(triple.approval_policy),
                approvals_reviewer: Some(triple.approvals_reviewer),
            });
        }
        Ok(seed)
    }

    /// Stores the account's seed axes (only the present ones);
    /// answers whether its row existed.
    pub fn set_policy_seed(
        &self,
        user_id: &str,
        seed: crate::settings::PolicySeed,
    ) -> Result<bool, AuthError> {
        let connection = self.open()?;
        let sandbox = seed.sandbox_mode.map(|mode| mode.as_str().to_owned());
        let policy = seed.approval_policy.map(encode_approval_policy);
        let reviewer = seed
            .approvals_reviewer
            .map(|reviewer| reviewer.as_str().to_owned());
        let updated = connection
            .execute(
                "UPDATE users SET
                    sandbox_mode = COALESCE(?2, sandbox_mode),
                    approval_policy = COALESCE(?3, approval_policy),
                    approvals_reviewer = COALESCE(?4, approvals_reviewer)
                 WHERE id = ?1",
                params![user_id, sandbox, policy, reviewer],
            )
            .map_err(db_error)?;
        Ok(updated > 0)
    }

    /// The username behind a user id — what admission states for a returning
    /// connection. An unknown id is `UserNotFound`; the caller decides the
    /// fallback it shows.
    pub fn username(&self, user_id: &str) -> Result<String, AuthError> {
        if user_id.is_empty() {
            return Ok(String::new());
        }
        let connection = self.open()?;
        let name: Option<String> = connection
            .query_row(
                "SELECT username FROM users WHERE id = ?1",
                [user_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?;
        name.ok_or(AuthError::UserNotFound)
    }

    /// Adds an account with a role: the admin surface beside [`Self::create`],
    /// which stays the bootstrap (first row only).
    pub fn add(
        &self,
        username: &str,
        password: &str,
        role: &str,
    ) -> Result<AccountSummary, AuthError> {
        if role != "admin" && role != "member" {
            return Err(AuthError::InvalidRole);
        }
        let username = username.trim();
        if !(1..=MAX_USERNAME_LENGTH).contains(&js_length(username)) {
            return Err(AuthError::AccountUsernameInvalid);
        }
        if js_length(password) < MIN_PASSWORD_LENGTH {
            return Err(AuthError::PasswordTooShort);
        }
        if js_length(password) > MAX_PASSWORD_LENGTH {
            return Err(AuthError::PasswordTooLong);
        }
        let connection = self.open()?;
        let id = crate::id::USER.mint();
        let stamp = creation_stamp();
        connection
            .execute(
                "INSERT INTO users
                 (id, username, password_hash, role, enabled, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5, ?5)",
                params![id, username, hash_password(password)?, role, stamp],
            )
            .map_err(|error| match &error {
                rusqlite::Error::SqliteFailure(failure, _)
                    if failure.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    AuthError::UsernameTaken
                }
                _ => db_error(error),
            })?;
        Ok(AccountSummary {
            id,
            username: username.to_owned(),
            created_at: stamp,
        })
    }

    /// The directory of accounts — verifiers never leave the store.
    pub fn list(&self) -> Result<Vec<AccountRow>, AuthError> {
        let connection = self.open()?;
        let mut statement = connection
            .prepare(
                "SELECT id, username, role, enabled, created_at
                 FROM users ORDER BY created_at, id",
            )
            .map_err(db_error)?;
        let rows = statement
            .query_map([], |row| {
                Ok(AccountRow {
                    id: row.get(0)?,
                    username: row.get(1)?,
                    role: row.get(2)?,
                    enabled: row.get::<_, i64>(3)? != 0,
                    created_at: row.get(4)?,
                })
            })
            .map_err(db_error)?
            .filter_map(Result::ok)
            .collect();
        Ok(rows)
    }

    /// Removes an account with everything that hangs from it: its device
    /// sessions and its ownership rows (the audit chain keeps its own
    /// evidence — append-only). The requester may not be the account, and
    /// the last admin survives.
    pub fn remove(&self, requester_user_id: &str, username: &str) -> Result<(), AuthError> {
        let mut connection = self.open()?;
        let (target, role) = self.identity(&connection, username)?;
        if target == requester_user_id {
            return Err(AuthError::SelfRemoval);
        }
        // One write transaction holds the count and the deletes: a
        // concurrent removal sees this one's result instead of the same
        // pre-removal picture, and only a live admin counts — the rule
        // `disable` applies, so removing the last enabled admin is
        // refused even when a disabled admin exists.
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        if role == "admin" {
            let admins: i64 = transaction
                .query_row(
                    "SELECT COUNT(*) FROM users
                     WHERE role = 'admin' AND enabled = 1 AND id != ?1",
                    [&target],
                    |row| row.get(0),
                )
                .map_err(db_error)?;
            if admins < 1 {
                return Err(AuthError::LastAdminRemoval);
            }
        }
        transaction
            .execute("DELETE FROM session_owners WHERE user_id = ?1", [&target])
            .map_err(db_error)?;
        transaction
            .execute("DELETE FROM device_sessions WHERE user_id = ?1", [&target])
            .map_err(db_error)?;
        transaction
            .execute("DELETE FROM users WHERE id = ?1", [&target])
            .map_err(db_error)?;
        transaction.commit().map_err(db_error)?;
        Ok(())
    }

    /// Signs an account off: sign-in stops, and its live sessions are
    /// revoked with it — a later re-enable must not resurrect
    /// credentials minted before the sign-off. (Session rows are live
    /// credentials, not history; the audit chain keeps the history.)
    /// The last enabled admin survives.
    pub fn disable(&self, username: &str) -> Result<(), AuthError> {
        let mut connection = self.open()?;
        let (target, role) = self.identity(&connection, username)?;
        // The count and the sign-off share one write transaction: a
        // concurrent admin operation sees this one's result.
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        if role == "admin" {
            let enabled: i64 = transaction
                .query_row(
                    "SELECT COUNT(*) FROM users WHERE role = 'admin' AND enabled = 1",
                    [],
                    |row| row.get(0),
                )
                .map_err(db_error)?;
            if enabled <= 1 {
                return Err(AuthError::LastAdminDisable);
            }
        }
        transaction
            .execute(
                "UPDATE users SET enabled = 0, updated_at = ?2 WHERE id = ?1",
                params![target, creation_stamp()],
            )
            .map_err(db_error)?;
        // The sign-off kills live credentials in the same transaction:
        // keeping the rows would let a later enable resurrect tokens
        // minted before the account was signed off.
        transaction
            .execute(
                "DELETE FROM device_sessions WHERE user_id = ?1",
                params![target],
            )
            .map_err(db_error)?;
        transaction.commit().map_err(db_error)?;
        Ok(())
    }

    /// Signs a disabled account back in; its old sessions stay revoked
    /// (disable killed them), so sign-in mints fresh ones.
    pub fn enable(&self, username: &str) -> Result<(), AuthError> {
        let connection = self.open()?;
        let (target, _) = self.identity(&connection, username)?;
        connection
            .execute(
                "UPDATE users SET enabled = 1, updated_at = ?2 WHERE id = ?1",
                params![target, creation_stamp()],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// The account id behind a username (the account-bound sandbox
    /// lifecycle names containers by it).
    pub fn id_of(&self, username: &str) -> Result<String, AuthError> {
        let connection = self.open()?;
        self.identity(&connection, username).map(|(id, _role)| id)
    }

    /// The id and role behind a username.
    fn identity(
        &self,
        connection: &Connection,
        username: &str,
    ) -> Result<(String, String), AuthError> {
        connection
            .query_row(
                "SELECT id, role FROM users WHERE username = ?1",
                [username],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db_error)?
            .ok_or(AuthError::UserNotFound)
    }

    fn count(&self) -> Result<i64, AuthError> {
        let connection = self.open()?;
        self.count_on(&connection)
    }

    fn count_on(&self, connection: &Connection) -> Result<i64, AuthError> {
        connection
            .query_row("SELECT COUNT(*) FROM users", [], |row| row.get(0))
            .map_err(db_error)
    }
}

/// Any stored verifier, for the timing decoy on an unknown username.
fn stored_hash(connection: &Connection) -> Result<Option<String>, AuthError> {
    connection
        .query_row(
            "SELECT password_hash FROM users ORDER BY created_at, id LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)
}

/// Hashes with argon2's defaults; the PHC string carries salt and parameters.
fn hash_password(password: &str) -> Result<String, AuthError> {
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|error| AuthError::Hash(error.to_string()))
}

/// Verifies against a stored PHC record. A record the hasher cannot read is
/// a named error — a broken verifier must never read as "wrong password".
fn verify_hash(password: &str, stored: &str) -> Result<bool, AuthError> {
    let parsed = PasswordHash::new(stored).map_err(|error| AuthError::Hash(error.to_string()))?;
    Ok(Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok())
}

/// The stored `approval_policy` column is the protocol value as
/// JSON (`"never"`, or the `granular` object) — the same bytes a
/// session stamp's `meta_json` carries.
fn encode_approval_policy(policy: crate::settings::ApprovalPolicy) -> String {
    serde_json::to_string(&openbutler_protocol::runtime::ApprovalPolicy::from(policy))
        .unwrap_or_else(|_| "\"on-request\"".to_owned())
}

fn decode_approval_policy(text: &str) -> Option<crate::settings::ApprovalPolicy> {
    serde_json::from_str::<openbutler_protocol::runtime::ApprovalPolicy>(text)
        .ok()
        .map(crate::settings::ApprovalPolicy::from)
}

/// A database failure under an auth operation: the OS's own wording, like
/// every other I/O failure the store reports.
fn db_error(error: rusqlite::Error) -> AuthError {
    AuthError::Io(std::io::Error::other(error.to_string()))
}
