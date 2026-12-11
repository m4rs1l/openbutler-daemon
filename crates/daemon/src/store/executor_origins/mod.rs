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
    pub fn claim(
        &self,
        origin: &str,
        account: &str,
        presented: Option<&str>,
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
                        "INSERT INTO executor_origins (origin, account_id, credential_hash, created_at_ms)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![origin, account, hash_credential(&credential), created_at_ms],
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
}
