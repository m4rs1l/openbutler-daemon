//! Per-account command-prefix rules: the durable half of the gate's
//! rule layer (spec: sandbox and approval policy axes, "Rules").
//!
//! One row per rule in the ledger database (`command_rules`), keyed by
//! the account id it governs. The empty account id is the host scope:
//! a machine session has no owner account, so its calls evaluate
//! against the host-scope rows exactly the way its policy triple
//! resolves from the host seed. Rules are stored in addition order
//! (`position`), so a list reads back the order they were added in and
//! the gate's most-restrictive-wins tie-breaks are deterministic.

use std::path::Path;

use openbutler_protocol::payloads::integrations::{
    RULE_JUSTIFICATION_MAX_BYTES, RULE_PATTERN_MAX_ALTERNATIVES, RULE_PATTERN_MAX_TOKENS,
    RULE_TOKEN_MAX_BYTES, RuleDecision,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

/// The host-scope account key: rules a machine session evaluates.
pub(crate) const HOST_SCOPE_ACCOUNT_ID: &str = "";

/// Rules one account may hold; the cap is refused by name at add, the
/// same discipline as the per-account MCP server cap.
pub(crate) const MAX_RULES_PER_ACCOUNT: usize = 128;

/// One stored rule as the gate and the listing read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredRule {
    pub(crate) id: String,
    pub(crate) account_id: String,
    /// One entry per token position; each entry is the literal
    /// alternatives that position accepts.
    pub(crate) pattern: Vec<Vec<String>>,
    pub(crate) decision: RuleDecision,
    pub(crate) justification: String,
}

/// A store refusal. The message *is* the contract.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CommandRuleError {
    #[error("{0}")]
    Refusal(String),
    /// A store failure — not a refusal, never dressed up as one.
    #[error("{0}")]
    Database(#[from] rusqlite::Error),
    /// The one writable/read-only open failing (schema, path, pragmas).
    #[error("{0}")]
    Ledger(#[from] crate::ledger::LedgerError),
}

fn decision_word(decision: RuleDecision) -> &'static str {
    match decision {
        RuleDecision::Allow => "allow",
        RuleDecision::Prompt => "prompt",
        RuleDecision::Forbidden => "forbidden",
    }
}

fn parse_decision(word: &str) -> Result<RuleDecision, CommandRuleError> {
    match word {
        "allow" => Ok(RuleDecision::Allow),
        "prompt" => Ok(RuleDecision::Prompt),
        "forbidden" => Ok(RuleDecision::Forbidden),
        other => Err(CommandRuleError::Refusal(format!(
            "A stored command rule carries an unknown decision \"{other}\"."
        ))),
    }
}

/// Validates one pattern against the wire bounds. The protocol payload
/// already refuses these shapes; the store repeats the check so no
/// caller can land a row the gate could not evaluate.
fn validate_pattern(pattern: &[Vec<String>]) -> Result<(), CommandRuleError> {
    if pattern.is_empty() || pattern.len() > RULE_PATTERN_MAX_TOKENS {
        return Err(CommandRuleError::Refusal(format!(
            "A command rule pattern needs 1-{RULE_PATTERN_MAX_TOKENS} token positions."
        )));
    }
    for alternatives in pattern {
        if alternatives.is_empty() || alternatives.len() > RULE_PATTERN_MAX_ALTERNATIVES {
            return Err(CommandRuleError::Refusal(format!(
                "Each token position of a command rule pattern allows 1-{RULE_PATTERN_MAX_ALTERNATIVES} alternatives."
            )));
        }
        for token in alternatives {
            if token.is_empty() || token.len() > RULE_TOKEN_MAX_BYTES {
                return Err(CommandRuleError::Refusal(format!(
                    "A command rule token must be 1-{RULE_TOKEN_MAX_BYTES} bytes."
                )));
            }
        }
    }
    Ok(())
}

fn rule_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredRule> {
    let account_id: String = row.get(1)?;
    let pattern_json: String = row.get(2)?;
    let pattern: Vec<Vec<String>> = serde_json::from_str(&pattern_json).unwrap_or_default();
    Ok(StoredRule {
        id: row.get(0)?,
        account_id,
        pattern,
        decision: parse_decision(row.get::<_, String>(3)?.as_str())
            .unwrap_or(RuleDecision::Forbidden),
        justification: row.get(4)?,
    })
}

/// Every rule `account_id` holds, in addition order. A data directory
/// with no database yet — or one whose file predates the `command_rules`
/// table and has not been opened writable since — answers an empty
/// list: the gate reads this on every shell call, and a fresh install
/// simply has no rules.
pub(crate) fn list_for_account(
    data_dir: &Path,
    account_id: &str,
) -> Result<Vec<StoredRule>, CommandRuleError> {
    let Some(connection) = crate::ledger::open_readonly(data_dir)? else {
        return Ok(Vec::new());
    };
    if !table_exists(&connection)? {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare(
        "SELECT rule_id, account_id, pattern_json, decision, justification FROM command_rules
         WHERE account_id = ?1 ORDER BY position, rule_id",
    )?;
    let rows = statement.query_map([account_id], rule_from_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn table_exists(connection: &Connection) -> Result<bool, CommandRuleError> {
    let found: Option<i64> = connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'command_rules'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

/// Adds one rule for `account_id` and answers the stored row. The cap
/// check and the insert run in one immediate transaction, so two
/// racing adds cannot both land past the cap.
pub(crate) fn add_for_account(
    data_dir: &Path,
    account_id: &str,
    pattern: Vec<Vec<String>>,
    decision: RuleDecision,
    justification: &str,
) -> Result<StoredRule, CommandRuleError> {
    validate_pattern(&pattern)?;
    if justification.len() > RULE_JUSTIFICATION_MAX_BYTES {
        return Err(CommandRuleError::Refusal(format!(
            "A command rule justification allows at most {RULE_JUSTIFICATION_MAX_BYTES} bytes."
        )));
    }
    let mut connection = crate::ledger::open_writable(data_dir)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let count: i64 = transaction.query_row(
        "SELECT COUNT(*) FROM command_rules WHERE account_id = ?1",
        [account_id],
        |row| row.get(0),
    )?;
    if count >= MAX_RULES_PER_ACCOUNT as i64 {
        return Err(CommandRuleError::Refusal(format!(
            "An account holds at most {MAX_RULES_PER_ACCOUNT} command rules."
        )));
    }
    let position: i64 = transaction.query_row(
        "SELECT COALESCE(MAX(position), -1) + 1 FROM command_rules WHERE account_id = ?1",
        [account_id],
        |row| row.get(0),
    )?;
    let id = uuid::Uuid::new_v4().simple().to_string();
    let pattern_json = serde_json::to_string(&pattern).map_err(|error| {
        CommandRuleError::Refusal(format!(
            "A command rule pattern could not be stored: {error}"
        ))
    })?;
    transaction.execute(
        "INSERT INTO command_rules (rule_id, account_id, pattern_json, decision, justification, position, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            id,
            account_id,
            pattern_json,
            decision_word(decision),
            justification,
            position,
            crate::ledger::now_ms()
        ],
    )?;
    transaction.commit()?;
    Ok(StoredRule {
        id,
        account_id: account_id.to_owned(),
        pattern,
        decision,
        justification: justification.to_owned(),
    })
}

/// Removes one rule owned by `account_id`; answers whether a row was
/// removed. Another account's rule id never matches.
pub(crate) fn remove_for_account(
    data_dir: &Path,
    account_id: &str,
    rule_id: &str,
) -> Result<bool, CommandRuleError> {
    let connection = crate::ledger::open_writable(data_dir)?;
    let removed = connection.execute(
        "DELETE FROM command_rules WHERE rule_id = ?1 AND account_id = ?2",
        params![rule_id, account_id],
    )?;
    Ok(removed > 0)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "ob-command-rules-{tag}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn rules_round_trip_in_addition_order_per_account() {
        let dir = temp_dir("roundtrip");
        let first = add_for_account(
            &dir,
            "usr-A",
            vec![vec!["git".into()], vec!["status".into(), "--short".into()]],
            RuleDecision::Allow,
            "read-only check",
        )
        .unwrap();
        let second = add_for_account(
            &dir,
            "usr-A",
            vec![vec!["rm".into()]],
            RuleDecision::Forbidden,
            "",
        )
        .unwrap();
        add_for_account(
            &dir,
            "usr-B",
            vec![vec!["git".into()]],
            RuleDecision::Prompt,
            "ask first",
        )
        .unwrap();

        let rules = list_for_account(&dir, "usr-A").unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].id, first.id);
        assert_eq!(
            rules[0].pattern,
            vec![vec!["git"], vec!["status", "--short"]]
        );
        assert_eq!(rules[0].decision, RuleDecision::Allow);
        assert_eq!(rules[0].justification, "read-only check");
        assert_eq!(rules[1].id, second.id);
        assert_eq!(rules[1].decision, RuleDecision::Forbidden);
        assert!(rules[1].justification.is_empty());

        // The other account and the host scope see only their own rows.
        assert_eq!(list_for_account(&dir, "usr-B").unwrap().len(), 1);
        assert!(
            list_for_account(&dir, HOST_SCOPE_ACCOUNT_ID)
                .unwrap()
                .is_empty()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_database_reads_as_no_rules() {
        let dir = temp_dir("missing");
        assert!(list_for_account(&dir, "usr-A").unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_only_takes_the_owning_accounts_row() {
        let dir = temp_dir("remove");
        let rule = add_for_account(
            &dir,
            "usr-A",
            vec![vec!["rm".into()]],
            RuleDecision::Forbidden,
            "",
        )
        .unwrap();
        assert!(!remove_for_account(&dir, "usr-B", &rule.id).unwrap());
        assert_eq!(list_for_account(&dir, "usr-A").unwrap().len(), 1);
        assert!(remove_for_account(&dir, "usr-A", &rule.id).unwrap());
        assert!(!remove_for_account(&dir, "usr-A", &rule.id).unwrap());
        assert!(list_for_account(&dir, "usr-A").unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_cap_refuses_the_add_that_would_pass_it() {
        let dir = temp_dir("cap");
        for index in 0..MAX_RULES_PER_ACCOUNT {
            add_for_account(
                &dir,
                "usr-A",
                vec![vec![format!("cmd{index}")]],
                RuleDecision::Allow,
                "",
            )
            .unwrap();
        }
        let error = add_for_account(
            &dir,
            "usr-A",
            vec![vec!["one-more".into()]],
            RuleDecision::Allow,
            "",
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("An account holds at most {MAX_RULES_PER_ACCOUNT} command rules.")
        );
        // The cap is per account: another account still adds freely.
        add_for_account(
            &dir,
            "usr-B",
            vec![vec!["one-more".into()]],
            RuleDecision::Allow,
            "",
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn out_of_bounds_shapes_are_refused_by_name() {
        let dir = temp_dir("bounds");
        let too_many_positions = add_for_account(
            &dir,
            "usr-A",
            vec![vec!["x".into()]; RULE_PATTERN_MAX_TOKENS + 1],
            RuleDecision::Allow,
            "",
        )
        .unwrap_err();
        assert!(too_many_positions.to_string().contains("token positions"));
        let empty_alternatives =
            add_for_account(&dir, "usr-A", vec![Vec::new()], RuleDecision::Allow, "").unwrap_err();
        assert!(empty_alternatives.to_string().contains("alternatives"));
        let long_token = add_for_account(
            &dir,
            "usr-A",
            vec![vec!["x".repeat(RULE_TOKEN_MAX_BYTES + 1)]],
            RuleDecision::Allow,
            "",
        )
        .unwrap_err();
        assert!(long_token.to_string().contains("bytes"));
        let long_justification = add_for_account(
            &dir,
            "usr-A",
            vec![vec!["x".into()]],
            RuleDecision::Allow,
            &"y".repeat(RULE_JUSTIFICATION_MAX_BYTES + 1),
        )
        .unwrap_err();
        assert!(long_justification.to_string().contains("justification"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
