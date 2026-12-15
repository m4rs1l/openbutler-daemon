//! `rules.manage`: per-account command-prefix rules for the gate.
//!
//! Authority mirrors `sandbox.network` (the same `Identity`
//! capability gate in the catalog): a scoped caller acts on its own
//! account only — naming another is refused; the machine identity
//! may name any account, and naming none manages the host scope its
//! own sessions evaluate against (the ownerless case the policy
//! triple's host seed answers the same way). An unsigned caller is
//! refused before account resolution — the identity key is the gate.
//!
//! The wire names accounts by username; the store keys rows by the
//! account id the username resolves to, plus the empty host-scope key.

use std::path::Path;

use openbutler_protocol::DaemonRequest;
use openbutler_protocol::payloads::integrations::{
    RuleRecord, RulesListAnswer, RulesManagePayload,
};
use serde_json::{Value, json};

use super::DispatchState;
use crate::store::command_rules::{
    HOST_SCOPE_ACCOUNT_ID, StoredRule, add_for_account, list_for_account, remove_for_account,
};

fn username_id(data_dir: &Path, username: &str) -> Result<String, String> {
    crate::auth::UserStore::new(data_dir)
        .id_of(username)
        .map_err(|_| format!("Unknown account \"{username}\"."))
}

/// Resolves the target account: `(account_id, account_name)` where the
/// name rides only on machine-identity answers that named an account.
fn resolve_account(
    data_dir: &Path,
    caller: &str,
    named: Option<&str>,
    machine: bool,
) -> Result<(String, Option<String>), String> {
    match (machine, caller.is_empty(), named) {
        (true, _, Some(name)) => Ok((username_id(data_dir, name)?, Some(name.to_owned()))),
        (true, _, None) => Ok((HOST_SCOPE_ACCOUNT_ID.to_owned(), None)),
        (false, true, _) => Err("Command rules need a signed-in account.".to_owned()),
        (false, false, None) => Ok((caller.to_owned(), None)),
        (false, false, Some(name)) => {
            let id = username_id(data_dir, name)?;
            if id == caller {
                Ok((id, None))
            } else {
                Err("Cannot manage another account's command rules.".to_owned())
            }
        }
    }
}

fn record(rule: &StoredRule, account_name: &Option<String>) -> RuleRecord {
    RuleRecord {
        id: rule.id.clone(),
        pattern: rule.pattern.clone(),
        decision: rule.decision,
        justification: rule.justification.clone(),
        account: account_name.clone(),
    }
}

/// One pattern as a screen line reads: positions space-joined,
/// alternatives `|`-joined (`git|hg status`).
fn pattern_text(pattern: &[Vec<String>]) -> String {
    pattern
        .iter()
        .map(|alternatives| alternatives.join("|"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn decision_text(
    decision: openbutler_protocol::payloads::integrations::RuleDecision,
) -> &'static str {
    match decision {
        openbutler_protocol::payloads::integrations::RuleDecision::Allow => "allow",
        openbutler_protocol::payloads::integrations::RuleDecision::Prompt => "prompt",
        openbutler_protocol::payloads::integrations::RuleDecision::Forbidden => "forbidden",
    }
}

pub fn manage(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> Result<Value, String> {
    let payload: RulesManagePayload = request.parse().map_err(|error| error.to_string())?;
    let (account_id, account_name) = resolve_account(
        data_dir,
        state.user(),
        payload.account.as_deref(),
        state.is_machine_identity(),
    )?;

    match payload.command.as_deref() {
        None | Some("list") => {
            let rules =
                list_for_account(data_dir, &account_id).map_err(|error| error.to_string())?;
            let records: Vec<RuleRecord> = rules
                .iter()
                .map(|rule| record(rule, &account_name))
                .collect();
            let mut lines = vec![crate::shape::section_line("Command rules")];
            if records.is_empty() {
                lines.push(crate::shape::screen_line(
                    "info",
                    "No command rules configured.",
                ));
            } else {
                let rows: Vec<Vec<String>> = rules
                    .iter()
                    .map(|rule| {
                        vec![
                            pattern_text(&rule.pattern),
                            decision_text(rule.decision).to_owned(),
                            rule.justification.clone(),
                        ]
                    })
                    .collect();
                lines.extend(crate::shape::table_lines(
                    &["PATTERN", "DECISION", "JUSTIFICATION"],
                    &rows,
                ));
            }
            lines.push(crate::shape::screen_line(
                "info",
                "Manage command rules with openbutler rules.",
            ));
            lines.push(crate::shape::screen_line("plain", ""));
            let mut answer = serde_json::to_value(RulesListAnswer { rules: records })
                .map_err(|error| error.to_string())?;
            if let Some(object) = answer.as_object_mut() {
                object.insert("lines".to_owned(), json!(lines));
            }
            Ok(answer)
        }
        Some("add") => {
            let pattern = payload
                .pattern
                .clone()
                .ok_or_else(|| "rules.manage add needs a pattern.".to_owned())?;
            let decision = payload
                .decision
                .ok_or_else(|| "rules.manage add needs a decision.".to_owned())?;
            let rule = add_for_account(
                data_dir,
                &account_id,
                pattern,
                decision,
                payload.justification.as_deref().unwrap_or(""),
            )
            .map_err(|error| error.to_string())?;
            let id = rule.id.clone();
            let mut answer = serde_json::to_value(record(&rule, &account_name))
                .map_err(|error| error.to_string())?;
            if let Some(object) = answer.as_object_mut() {
                object.insert(
                    "lines".to_owned(),
                    json!([crate::shape::screen_line(
                        "success",
                        format!("Saved command rule {id}."),
                    )]),
                );
            }
            Ok(answer)
        }
        Some("remove") => {
            let rule_id = payload
                .rule_id
                .clone()
                .ok_or_else(|| "rules.manage remove needs a ruleId.".to_owned())?;
            if !remove_for_account(data_dir, &account_id, &rule_id)
                .map_err(|error| error.to_string())?
            {
                return Err(format!("Command rule {rule_id} is not configured."));
            }
            Ok(json!({
                "id": rule_id,
                "removed": true,
                "lines": [crate::shape::screen_line(
                    "success",
                    format!("Removed command rule {rule_id}."),
                )],
            }))
        }
        Some(_) => Err("rules.manage action must be list, add, or remove.".to_owned()),
    }
}
