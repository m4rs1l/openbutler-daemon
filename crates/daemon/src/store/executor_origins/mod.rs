//! Executor origin enrollments: which account claimed which origin,
//! proven by a per-origin credential minted at first claim.
//!
//! The in-memory registry decides routing for live connections; this
//! table is the durable half of the claim — an origin enrolled to one
//! account cannot be claimed from another machine (or another
//! account) presenting only a session token, and the binding
//! survives daemon restarts (spec: remote client executor, pairing
//! identity). Only the credential's SHA-256 hex is stored; the
//! plaintext exists exactly once, in the enrollment answer.

use std::fmt::Display;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::auth::{AuthError, ct_eq, hex_encode, now_ms};
use crate::ledger;

/// The verdict of one origin claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimOutcome {
    /// First claim: the credential was minted and its hash stored.
    /// The plaintext travels home in the subscribe ack, exactly once.
    Enrolled(String),
    /// The presented credential matches the enrolled hash.
    Existing,
    /// Another account holds this origin.
    RefusedAccount,
    /// The origin is enrolled but the presented credential is absent
    /// or wrong — including every claim after the first.
    RefusedCredential,
}

/// One durable enrollment row as listings read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginEnrollment {
    pub origin: String,
    pub label: String,
    pub platform: String,
}

/// The enrollment store. Every method is safe on a fresh data directory.
pub struct ExecutorOriginStore {
    data_dir: PathBuf,
}

impl ExecutorOriginStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_owned(),
        }
    }

    fn database_error(&self, error: impl Display) -> AuthError {
        AuthError::SessionStoreDatabase {
            path: ledger::db_path(&self.data_dir).display().to_string(),
            message: error.to_string(),
        }
    }

    fn open(&self) -> Result<Connection, AuthError> {
        ledger::open_writable(&self.data_dir).map_err(|error| self.database_error(error))
    }

    /// Claims `origin` for `account` under the presented credential:
    /// enrolls on first sight (minting the credential), verifies on
    /// every later claim. One transaction: two racing claims cannot
    /// both enroll.
    #[allow(dead_code)]
    pub fn claim(
        &self,
        origin: &str,
        account: &str,
        presented: Option<&str>,
    ) -> Result<ClaimOutcome, AuthError> {
        self.claim_with_fields(origin, account, presented, None, None)
    }

    /// [`claim`](Self::claim) with the machine's self-description:
    /// a first claim stores the label/platform it arrives with, a
    /// later claim refreshes them when it presents new values.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_with_fields(
        &self,
        origin: &str,
        account: &str,
        presented: Option<&str>,
        label: Option<&str>,
        platform: Option<&str>,
    ) -> Result<ClaimOutcome, AuthError> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| self.database_error(error))?;
        let row: Option<(String, String)> = transaction
            .query_row(
                "SELECT account_id, credential_hash FROM executor_origins WHERE origin = ?1",
                [origin],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| self.database_error(error))?;
        let outcome = match row {
            None => {
                let credential = format!(
                    "{}{}",
                    uuid::Uuid::new_v4().simple(),
                    uuid::Uuid::new_v4().simple()
                );
                let created_at_ms = i64::try_from(now_ms()).map_err(|_| {
                    self.database_error("enrollment timestamp is outside the database range")
                })?;
                transaction
                    .execute(
                        "INSERT INTO executor_origins (origin, account_id, credential_hash, label, platform, created_at_ms)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![
                            origin,
                            account,
                            hash_credential(&credential),
                            label.unwrap_or(""),
                            platform.unwrap_or(""),
                            created_at_ms
                        ],
                    )
                    .map_err(|error| self.database_error(error))?;
                ClaimOutcome::Enrolled(credential)
            }
            Some((enrolled_account, stored_hash)) => {
                if enrolled_account != account {
                    ClaimOutcome::RefusedAccount
                } else if presented
                    .map(|candidate| {
                        ct_eq(
                            hash_credential(candidate).as_bytes(),
                            stored_hash.as_bytes(),
                        )
                    })
                    .unwrap_or(false)
                {
                    ClaimOutcome::Existing
                } else {
                    ClaimOutcome::RefusedCredential
                }
            }
        };
        if outcome == ClaimOutcome::Existing {
            if let Some(label) = label.filter(|value| !value.is_empty()) {
                transaction
                    .execute(
                        "UPDATE executor_origins SET label = ?1 WHERE origin = ?2",
                        params![label, origin],
                    )
                    .map_err(|error| self.database_error(error))?;
            }
            if let Some(platform) = platform.filter(|value| !value.is_empty()) {
                transaction
                    .execute(
                        "UPDATE executor_origins SET platform = ?1 WHERE origin = ?2",
                        params![platform, origin],
                    )
                    .map_err(|error| self.database_error(error))?;
            }
        }
        transaction
            .commit()
            .map_err(|error| self.database_error(error))?;
        Ok(outcome)
    }

    /// Drops one enrollment owned by `account` (the subscribe ack
    /// could not be delivered, so the fresh credential never reached
    /// its machine: the claim rolls back and a retry re-enrolls).
    /// Answers whether a row was removed.
    pub fn revoke(&self, origin: &str, account: &str) -> Result<bool, AuthError> {
        let connection = self.open()?;
        let removed = connection
            .execute(
                "DELETE FROM executor_origins WHERE origin = ?1 AND account_id = ?2",
                params![origin, account],
            )
            .map_err(|error| self.database_error(error))?;
        Ok(removed > 0)
    }

    /// The platform an origin enrolled with, when it told us one.
    pub fn platform_of(&self, origin: &str) -> Result<Option<String>, AuthError> {
        let connection = self.open()?;
        let platform: Option<String> = connection
            .query_row(
                "SELECT platform FROM executor_origins WHERE origin = ?1",
                [origin],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| self.database_error(error))?;
        Ok(platform.filter(|value| !value.is_empty()))
    }

    /// Every enrollment this account holds, oldest first.
    pub fn list_for_account(&self, account: &str) -> Result<Vec<OriginEnrollment>, AuthError> {
        let connection = self.open()?;
        let mut statement = connection
            .prepare(
                "SELECT origin, label, platform FROM executor_origins
                 WHERE account_id = ?1 ORDER BY created_at_ms, origin",
            )
            .map_err(|error| self.database_error(error))?;
        let rows = statement
            .query_map([account], |row| {
                Ok(OriginEnrollment {
                    origin: row.get(0)?,
                    label: row.get(1)?,
                    platform: row.get(2)?,
                })
            })
            .map_err(|error| self.database_error(error))?;
        let mut enrollments = Vec::new();
        for row in rows {
            enrollments.push(row.map_err(|error| self.database_error(error))?);
        }
        Ok(enrollments)
    }
}

fn hash_credential(credential: &str) -> String {
    hex_encode(&Sha256::digest(credential.as_bytes()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "ob-executor-origins-{tag}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn claim_enrolls_once_then_requires_the_credential() {
        let dir = temp_dir("claim");
        let store = ExecutorOriginStore::new(&dir);

        let ClaimOutcome::Enrolled(credential) = store.claim("machine-a", "usr-A", None).unwrap()
        else {
            panic!("first claim enrolls");
        };
        assert_eq!(credential.len(), 64, "two uuids of hex");

        // No credential, then a wrong one: both refused, row untouched.
        assert_eq!(
            store.claim("machine-a", "usr-A", None).unwrap(),
            ClaimOutcome::RefusedCredential
        );
        assert_eq!(
            store
                .claim("machine-a", "usr-A", Some("not-the-credential"))
                .unwrap(),
            ClaimOutcome::RefusedCredential
        );
        // The right credential re-claims.
        assert_eq!(
            store
                .claim("machine-a", "usr-A", Some(&credential))
                .unwrap(),
            ClaimOutcome::Existing
        );
        // Another account never enrolls over the top, credential or not.
        assert_eq!(
            store
                .claim("machine-a", "usr-B", Some(&credential))
                .unwrap(),
            ClaimOutcome::RefusedAccount
        );
        assert_eq!(
            store.claim("machine-a", "usr-B", None).unwrap(),
            ClaimOutcome::RefusedAccount
        );

        // Revoke (ack lost) releases the origin for a fresh enrollment.
        assert!(store.revoke("machine-a", "usr-A").unwrap());
        assert!(!store.revoke("machine-a", "usr-A").unwrap());
        let ClaimOutcome::Enrolled(second) = store.claim("machine-a", "usr-B", None).unwrap()
        else {
            panic!("re-enroll after revoke");
        };
        assert_ne!(second, credential, "a fresh enrollment mints fresh");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enrollment_persists_label_and_platform() {
        let dir = temp_dir("label");
        let store = ExecutorOriginStore::new(&dir);
        let ClaimOutcome::Enrolled(credential) = store
            .claim_with_fields(
                "machine-a",
                "usr-A",
                None,
                Some("DESK-1"),
                Some("windows-x86_64"),
            )
            .unwrap()
        else {
            panic!("first claim enrolls");
        };
        assert_eq!(
            store
                .claim_with_fields(
                    "machine-a",
                    "usr-A",
                    Some(&credential),
                    Some("DESK-1"),
                    Some("windows-x86_64"),
                )
                .unwrap(),
            ClaimOutcome::Existing
        );
        let rows = store.list_for_account("usr-A").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].origin, "machine-a");
        assert_eq!(rows[0].label, "DESK-1");
        assert_eq!(rows[0].platform, "windows-x86_64");
        assert_eq!(
            store.platform_of("machine-a").unwrap().as_deref(),
            Some("windows-x86_64")
        );
        assert!(store.list_for_account("usr-B").unwrap().is_empty());
        assert_eq!(store.platform_of("machine-never").unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_shape_database_gains_the_label_columns_on_open() {
        let dir = temp_dir("migrate");
        {
            let conn = rusqlite::Connection::open(crate::ledger::db_path(&dir)).unwrap();
            conn.execute_batch(
                "CREATE TABLE executor_origins (
                    origin TEXT PRIMARY KEY,
                    account_id TEXT NOT NULL,
                    credential_hash TEXT NOT NULL,
                    created_at_ms INTEGER NOT NULL
                );
                INSERT INTO executor_origins VALUES ('machine-old', 'usr-A', 'hash', 1);
                PRAGMA user_version = 18;",
            )
            .unwrap();
        }
        let store = ExecutorOriginStore::new(&dir);
        let rows = store.list_for_account("usr-A").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].origin, "machine-old");
        assert!(rows[0].label.is_empty() && rows[0].platform.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
