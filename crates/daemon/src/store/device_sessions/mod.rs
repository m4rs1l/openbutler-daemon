//! Transactional device sessions stored in `openbutler.db`, with legacy JSON import.

use std::fmt::Display;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use base64::Engine;
use openbutler_protocol::constants::MAX_SESSIONS_PER_ACCOUNT;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::auth::{AuthError, ct_eq, hex_encode, iso_from_ms};
use crate::ledger;

const MIGRATION_KEY: &str = "device_sessions_migrated";
const LAST_SEEN_REFRESH_MS: u64 = 60 * 60 * 1000;

/// A session lives thirty days. Fixed, not sliding.
pub const SESSION_TTL_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// A freshly issued session: the token's plaintext exists exactly once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuedSession {
    pub id: String,
    pub user_id: String,
    pub token: String,
    pub expires_at_ms: u64,
}

/// The non-secret identity and lifetime of a verified session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSession {
    pub id: String,
    pub user_id: String,
    pub expires_at_ms: u64,
}

/// A session as the owner sees it: no secret, only its identity and lifetime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub device: String,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub last_seen_at_ms: u64,
}

/// The session store. Every method is safe on a fresh data directory.
pub struct SessionStore {
    data_dir: PathBuf,
}

impl SessionStore {
    /// The store lives beside the rest of the data directory.
    pub fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_owned(),
        }
    }

    /// Whether this device already holds a live session for the account:
    /// the repeat sign-in check. Expired rows never count.
    pub fn has_active(&self, user_id: &str, device: &str, now_ms: u64) -> Result<bool, AuthError> {
        let connection = self.open()?;
        let active: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM device_sessions
                 WHERE user_id = ?1 AND device = ?2 AND expires_at_ms > ?3",
                rusqlite::params![user_id, device, self.db_timestamp(now_ms)?],
                |row| row.get(0),
            )
            .map_err(|error| self.database_error(error))?;
        Ok(active > 0)
    }

    /// Revokes every live session one account holds on one device: a
    /// repeat sign-in REPLACES them. The password just proved
    /// ownership, and a client that lost its credential must not be
    /// locked out by the session it cannot present (the orphan
    /// deadlock found in live testing). Other devices are untouched.
    pub fn revoke_active(&self, user_id: &str, device: &str, now_ms: u64) -> Result<(), AuthError> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| self.database_error(error))?;
        transaction
            .execute(
                "DELETE FROM device_sessions
                 WHERE user_id = ?1 AND device = ?2 AND expires_at_ms > ?3",
                rusqlite::params![user_id, device, self.db_timestamp(now_ms)?],
            )
            .map_err(|error| self.database_error(error))?;
        transaction
            .commit()
            .map_err(|error| self.database_error(error))?;
        Ok(())
    }

    /// Mints a session, pruning expired records inside the same transaction.
    pub fn mint(
        &self,
        user_id: &str,
        device: &str,
        now_ms: u64,
    ) -> Result<IssuedSession, AuthError> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| self.database_error(error))?;
        transaction
            .execute(
                "DELETE FROM device_sessions WHERE expires_at_ms <= ?",
                [self.db_timestamp(now_ms)?],
            )
            .map_err(|error| self.database_error(error))?;
        let count: i64 = transaction
            .query_row(
                "SELECT COUNT(*) FROM device_sessions WHERE user_id = ?1",
                [user_id],
                |row| row.get(0),
            )
            .map_err(|error| self.database_error(error))?;
        if count >= MAX_SESSIONS_PER_ACCOUNT as i64 {
            return Err(AuthError::TooManySessions);
        }

        let id = random_hex(8)?;
        let token = format!(
            "obt_{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes(24)?)
        );
        let salt = random_bytes(16)?;
        let hash = hash_token(&salt, &token);
        let expires_at_ms = now_ms.saturating_add(SESSION_TTL_MS);
        self.insert_record(
            &transaction,
            &Record {
                id: id.clone(),
                user_id: user_id.to_owned(),
                device: device.to_owned(),
                salt,
                hash,
                created_at_ms: now_ms,
                expires_at_ms,
                last_seen_at_ms: now_ms,
            },
        )?;
        transaction
            .commit()
            .map_err(|error| self.database_error(error))?;
        Ok(IssuedSession {
            id,
            user_id: user_id.to_owned(),
            token,
            expires_at_ms,
        })
    }

    /// Verifies a token and returns its session id.
    pub fn verify(&self, token: &str, now_ms: u64) -> Result<Option<String>, AuthError> {
        self.verify_details(token, now_ms)
            .map(|details| details.map(|session| session.id))
    }

    /// Verifies a token and returns its id and expiry together.
    pub fn verify_details(
        &self,
        token: &str,
        now_ms: u64,
    ) -> Result<Option<VerifiedSession>, AuthError> {
        if token.is_empty() {
            return Ok(None);
        }
        let mut connection = self.open()?;
        // Read phase under a DEFERRED transaction: verification runs
        // on every connection lease tick and per frame, so it must
        // never take the write lock the turn's own saves need. The
        // last-seen refresh below is a single autocommit UPDATE that
        // takes the write lock only for the write itself. (An
        // IMMEDIATE transaction here starved under turn write load,
        // and its transient errors dropped live connections.)
        let (session, refresh) = {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Deferred)
                .map_err(|error| self.database_error(error))?;
            let records = self.read_records(&transaction)?;
            let mut found = None;
            for record in &records {
                if record.expires_at_ms <= now_ms {
                    continue;
                }
                let candidate = hash_token(&record.salt, token);
                if candidate.len() == record.hash.len() && ct_eq(&candidate, &record.hash) {
                    found = Some(VerifiedSession {
                        id: record.id.clone(),
                        user_id: record.user_id.clone(),
                        expires_at_ms: record.expires_at_ms,
                    });
                    break;
                }
            }
            let Some(session) = found else {
                return Ok(None);
            };
            // The account itself must still be live: a disabled or removed
            // account keeps no valid session even when its session row
            // survived the disable. Legacy rows without an account link
            // predate per-account sessions and carry no state to check.
            if !session.user_id.is_empty() {
                let enabled: Option<i64> = transaction
                    .query_row(
                        "SELECT enabled FROM users WHERE id = ?1",
                        [&session.user_id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|error| self.database_error(error))?;
                if enabled != Some(1) {
                    return Ok(None);
                }
            }
            let refresh = records
                .iter()
                .find(|record| record.id == session.id)
                .is_some_and(|record| {
                    now_ms.saturating_sub(record.last_seen_at_ms) >= LAST_SEEN_REFRESH_MS
                });
            (session, refresh)
        };
        if refresh {
            connection
                .execute(
                    "UPDATE device_sessions SET last_seen_at_ms = ? WHERE id = ?",
                    params![self.db_timestamp(now_ms)?, session.id],
                )
                .map_err(|error| self.database_error(error))?;
        }
        Ok(Some(session))
    }

    /// Every live session, oldest creation first.
    pub fn list(&self, now_ms: u64) -> Result<Vec<SessionSummary>, AuthError> {
        self.summarize(None, now_ms)
    }

    /// This account's live sessions, oldest first — the rows `device.list`
    /// renders for the account that asks; other accounts never appear.
    pub fn list_for_user(
        &self,
        user_id: &str,
        now_ms: u64,
    ) -> Result<Vec<SessionSummary>, AuthError> {
        self.summarize(Some(user_id), now_ms)
    }

    /// The account a session belongs to — the ownership check
    /// `device.revoke` runs before it deletes anything. An unknown id
    /// answers `None`.
    pub fn owner(&self, session_id: &str) -> Result<Option<String>, AuthError> {
        let connection = self.open()?;
        connection
            .query_row(
                "SELECT user_id FROM device_sessions WHERE id = ?1",
                [session_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| self.database_error(error))
    }

    /// The live rows (optionally one account's), oldest first.
    fn summarize(
        &self,
        user_id: Option<&str>,
        now_ms: u64,
    ) -> Result<Vec<SessionSummary>, AuthError> {
        let connection = self.open()?;
        let mut summaries: Vec<SessionSummary> = self
            .read_records(&connection)?
            .into_iter()
            .filter(|record| {
                record.expires_at_ms > now_ms
                    && user_id.is_none_or(|wanted| record.user_id == wanted)
            })
            .map(|record| SessionSummary {
                id: record.id,
                device: record.device,
                created_at_ms: record.created_at_ms,
                expires_at_ms: record.expires_at_ms,
                last_seen_at_ms: record.last_seen_at_ms,
            })
            .collect();
        summaries.sort_by_key(|summary| summary.created_at_ms);
        Ok(summaries)
    }

    /// The device label a session was minted with — what admission states
    /// for a connection that returns with a stored token. An unknown
    /// session answers empty (the screen then omits the label).
    pub fn device(&self, session_id: &str) -> Result<String, AuthError> {
        if session_id.is_empty() {
            return Ok(String::new());
        }
        let connection = self.open()?;
        let device: Option<String> = connection
            .query_row(
                "SELECT device FROM device_sessions WHERE id = ?1",
                [session_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| self.database_error(error))?;
        Ok(device.unwrap_or_default())
    }

    /// Removes one session and prunes expired records. The answer is
    /// about the session asked for: expired-row cleanup beside a miss
    /// never reads as a revoked session.
    pub fn revoke(&self, id: &str, now_ms: u64) -> Result<bool, AuthError> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| self.database_error(error))?;
        let removed = transaction
            .execute("DELETE FROM device_sessions WHERE id = ?1", [id])
            .map_err(|error| self.database_error(error))?;
        transaction
            .execute(
                "DELETE FROM device_sessions WHERE expires_at_ms <= ?1",
                [self.db_timestamp(now_ms)?],
            )
            .map_err(|error| self.database_error(error))?;
        transaction
            .commit()
            .map_err(|error| self.database_error(error))?;
        Ok(removed > 0)
    }

    /// Revokes every device session.
    /// Revokes every device session one account holds — used when that
    /// account's password changes, so an old credential dies with it.
    pub fn revoke_user(&self, user_id: &str, _now_ms: u64) -> Result<(), AuthError> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| self.database_error(error))?;
        transaction
            .execute("DELETE FROM device_sessions WHERE user_id = ?1", [user_id])
            .map_err(|error| self.database_error(error))?;
        transaction
            .commit()
            .map_err(|error| self.database_error(error))?;
        Ok(())
    }

    pub fn revoke_all(&self, _now_ms: u64) -> Result<(), AuthError> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| self.database_error(error))?;
        transaction
            .execute("DELETE FROM device_sessions", [])
            .map_err(|error| self.database_error(error))?;
        transaction
            .commit()
            .map_err(|error| self.database_error(error))?;
        Ok(())
    }

    fn open(&self) -> Result<Connection, AuthError> {
        let mut connection =
            ledger::open_writable(&self.data_dir).map_err(|error| self.database_error(error))?;
        self.migrate_legacy(&mut connection)?;
        Ok(connection)
    }

    fn migrate_legacy(&self, connection: &mut Connection) -> Result<(), AuthError> {
        let migrated = connection
            .query_row(
                "SELECT value FROM openbutler_state WHERE key = ?",
                [MIGRATION_KEY],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| self.database_error(error))?;
        if migrated.is_some() {
            return Ok(());
        }

        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| self.database_error(error))?;
        let already_migrated = transaction
            .query_row(
                "SELECT value FROM openbutler_state WHERE key = ?",
                [MIGRATION_KEY],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| self.database_error(error))?;
        if already_migrated.is_none() {
            for record in self.read_legacy()? {
                self.insert_record(&transaction, &record)?;
            }
            transaction
                .execute(
                    "INSERT INTO openbutler_state (key, value) VALUES (?, ?)",
                    params![MIGRATION_KEY, "1"],
                )
                .map_err(|error| self.database_error(error))?;
        }
        transaction
            .commit()
            .map_err(|error| self.database_error(error))?;
        Ok(())
    }

    fn read_legacy(&self) -> Result<Vec<Record>, AuthError> {
        let path = self.data_dir.join("sessions.json");
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(AuthError::Io(error)),
        };
        let path = path.display().to_string();
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|_| AuthError::SessionStoreNotJson { path: path.clone() })?;
        let object = parsed
            .as_object()
            .ok_or_else(|| AuthError::SessionStoreNotObject { path: path.clone() })?;
        if object.get("version").and_then(Value::as_u64) != Some(1) {
            return Err(AuthError::SessionStoreMalformed { path });
        }
        let sessions = object
            .get("sessions")
            .and_then(Value::as_array)
            .ok_or_else(|| AuthError::SessionStoreMalformed { path: path.clone() })?;

        let mut records = Vec::with_capacity(sessions.len());
        for value in sessions {
            let record = value
                .as_object()
                .ok_or_else(|| AuthError::SessionStoreMalformed { path: path.clone() })?;
            let text = |name: &str| record.get(name).and_then(Value::as_str);
            let number = |name: &str| record.get(name).and_then(Value::as_u64);
            let (Some(id), Some(device), Some(salt), Some(hash)) =
                (text("id"), text("device"), text("salt"), text("hash"))
            else {
                return Err(AuthError::SessionStoreMalformed { path });
            };
            let (Some(created_at_ms), Some(expires_at_ms), Some(last_seen_at_ms)) = (
                number("createdAtMs"),
                number("expiresAtMs"),
                number("lastSeenAtMs"),
            ) else {
                return Err(AuthError::SessionStoreMalformed { path });
            };
            records.push(Record {
                id: id.to_owned(),
                user_id: String::new(),
                device: device.to_owned(),
                salt: decode_hex(salt)
                    .ok_or_else(|| AuthError::SessionStoreMalformed { path: path.clone() })?,
                hash: decode_hex(hash)
                    .ok_or_else(|| AuthError::SessionStoreMalformed { path: path.clone() })?,
                created_at_ms,
                expires_at_ms,
                last_seen_at_ms,
            });
        }
        Ok(records)
    }

    fn read_records(&self, connection: &Connection) -> Result<Vec<Record>, AuthError> {
        let mut statement = connection
            .prepare(
                "SELECT id, device, salt, hash, created_at_ms, expires_at_ms, last_seen_at_ms, user_id
                 FROM device_sessions",
            )
            .map_err(|error| self.database_error(error))?;
        let rows = statement
            .query_map([], |row| {
                Ok(DbRecord {
                    id: row.get(0)?,
                    device: row.get(1)?,
                    salt: row.get(2)?,
                    hash: row.get(3)?,
                    created_at_ms: row.get(4)?,
                    expires_at_ms: row.get(5)?,
                    last_seen_at_ms: row.get(6)?,
                    user_id: row.get(7)?,
                })
            })
            .map_err(|error| self.database_error(error))?;
        let mut records = Vec::new();
        for row in rows {
            let row = row.map_err(|error| self.database_error(error))?;
            records.push(Record {
                id: row.id,
                device: row.device,
                salt: row.salt,
                hash: row.hash,
                created_at_ms: self.db_u64(row.created_at_ms)?,
                expires_at_ms: self.db_u64(row.expires_at_ms)?,
                last_seen_at_ms: self.db_u64(row.last_seen_at_ms)?,
                user_id: row.user_id,
            });
        }
        Ok(records)
    }

    fn insert_record(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        record: &Record,
    ) -> Result<(), AuthError> {
        transaction
            .execute(
                "INSERT INTO device_sessions
                 (id, device, salt, hash, created_at_ms, expires_at_ms, last_seen_at_ms, user_id)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    record.id,
                    record.device,
                    record.salt.as_slice(),
                    record.hash.as_slice(),
                    self.db_timestamp(record.created_at_ms)?,
                    self.db_timestamp(record.expires_at_ms)?,
                    self.db_timestamp(record.last_seen_at_ms)?,
                    record.user_id,
                ],
            )
            .map_err(|error| self.database_error(error))?;
        Ok(())
    }

    fn database_error(&self, error: impl Display) -> AuthError {
        AuthError::SessionStoreDatabase {
            path: crate::ledger::db_path(&self.data_dir).display().to_string(),
            message: error.to_string(),
        }
    }

    fn db_timestamp(&self, value: u64) -> Result<i64, AuthError> {
        i64::try_from(value).map_err(|_| AuthError::SessionStoreDatabase {
            path: crate::ledger::db_path(&self.data_dir).display().to_string(),
            message: "session timestamp is outside the database range".to_owned(),
        })
    }

    fn db_u64(&self, value: i64) -> Result<u64, AuthError> {
        u64::try_from(value).map_err(|_| AuthError::SessionStoreDatabase {
            path: crate::ledger::db_path(&self.data_dir).display().to_string(),
            message: "session timestamp is negative".to_owned(),
        })
    }
}

#[derive(Clone)]
struct Record {
    id: String,
    user_id: String,
    device: String,
    salt: Vec<u8>,
    hash: Vec<u8>,
    created_at_ms: u64,
    expires_at_ms: u64,
    last_seen_at_ms: u64,
}

struct DbRecord {
    id: String,
    user_id: String,
    device: String,
    salt: Vec<u8>,
    hash: Vec<u8>,
    created_at_ms: i64,
    expires_at_ms: i64,
    last_seen_at_ms: i64,
}

/// The ISO stamp of a session's expiry, for the wire.
pub fn expires_at_iso(issued: &IssuedSession) -> String {
    iso_from_ms(issued.expires_at_ms)
}

fn random_bytes(len: usize) -> Result<Vec<u8>, AuthError> {
    let mut bytes = vec![0u8; len];
    getrandom::fill(&mut bytes).map_err(|error| AuthError::Entropy(error.to_string()))?;
    Ok(bytes)
}

fn random_hex(len: usize) -> Result<String, AuthError> {
    Ok(hex_encode(&random_bytes(len)?))
}

/// SHA-256 over salt bytes then the token's UTF-8.
fn hash_token(salt: &[u8], token: &str) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(salt);
    hasher.update(token.as_bytes());
    hasher.finalize().to_vec()
}

/// `Buffer.from(salt, 'hex')` semantics for legacy records.
fn decode_hex(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let high = (pair[0] as char).to_digit(16)?;
            let low = (pair[1] as char).to_digit(16)?;
            Some(((high << 4) | low) as u8)
        })
        .collect()
}
