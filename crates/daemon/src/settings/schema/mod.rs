//! Closed schemas: what each settings document may say, and the exact
//! refusal for everything else.
//!
//! A typo that silently fell back to a default is a bug that surfaces days
//! later; here it fails at load with the known set named. Source:
//! `settings.ts` L226-L1150 (read 2026-11-16). Every message is the
//! contract — tests pin them byte for byte.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::SettingsError;
use crate::listen_target::{ListenTargetError, parse_listen_target};
use crate::shape::as_record;

use enums::{is_shell_setting_value, is_variant_id};
use helpers::{string_array, timeout_seconds};
use keys::{KNOWN_KEYS, SHELL_PRESETS, known};

mod custodian;
mod enums;
mod helpers;
mod keys;
mod mcp;
mod provider;
mod roles;
mod secrets;
mod store;

pub use custodian::parse_custodian_settings;
pub use enums::{
    ApprovalPolicy, ApprovalsReviewer, GranularPolicy, PolicySeed, PolicyTriple, SandboxMode, Theme,
};
pub use mcp::{McpOAuthSettings, McpServerState, parse_mcp_server_state};
pub use provider::{ProviderModelSpec, ProviderState, parse_provider_state};
pub use roles::{CustodianSettings, RoleBinding, WorkerCaps, parse_roles};
pub use secrets::{ProviderSecrets, SecretsStore, parse_secrets};
pub use store::{BackupScheduleSettings, DaemonSettings, SettingsStore, default_settings};

pub fn parse_store(doc: &Map<String, Value>) -> Result<SettingsStore, SettingsError> {
    for key in doc.keys() {
        if !KNOWN_KEYS.contains(&key.as_str()) {
            return Err(SettingsError(format!(
                "{key} is not a setting openbutler knows (known: {})",
                known(&KNOWN_KEYS)
            )));
        }
    }

    let mut settings = default_settings();

    if let Some(raw_providers) = doc.get("providers").and_then(as_record) {
        for (id, raw) in raw_providers {
            settings
                .providers
                .insert(id.clone(), parse_provider_state(raw, id)?);
        }
    }

    if let Some(raw_order) = doc.get("providerOrder") {
        let order = string_array(raw_order, "providerOrder")?;
        settings.provider_order = order
            .into_iter()
            .filter(|id| settings.providers.contains_key(id))
            .collect();
    }
    for id in settings.providers.keys() {
        if !settings.provider_order.contains(id) {
            settings.provider_order.push(id.clone());
        }
    }

    // Legacy `defaultProvider`/`defaultModel` keys are read-and-dropped:
    // there is no default pair anymore, and old files must keep loading.
    if let Some(value) = doc.get("reasoning") {
        let Some(text) = value.as_str() else {
            return Err(SettingsError(
                "reasoning must be a valid model variant id".to_owned(),
            ));
        };
        if !is_variant_id(text) {
            return Err(SettingsError(
                "reasoning must be a valid model variant id".to_owned(),
            ));
        }
        settings.reasoning = Some(text.to_owned());
    }
    if let Some(value) = doc.get("showReasoning") {
        let Some(flag) = value.as_bool() else {
            return Err(SettingsError("showReasoning must be a boolean".to_owned()));
        };
        settings.show_reasoning = Some(flag);
    }
    if let Some(value) = doc.get("theme") {
        let Some(text) = value.as_str() else {
            return Err(SettingsError(
                "theme must be Dark, Light, or System".to_owned(),
            ));
        };
        settings.theme = Some(match text {
            "Dark" => Theme::Dark,
            "Light" => Theme::Light,
            "System" => Theme::System,
            _ => {
                return Err(SettingsError(
                    "theme must be Dark, Light, or System".to_owned(),
                ));
            }
        });
    }
    if let Some(value) = doc.get("commandShell") {
        let shell = value.as_str().map(str::trim).unwrap_or("");
        if !is_shell_setting_value(shell) {
            return Err(SettingsError(format!(
                "commandShell must be one of {} or an executable path",
                SHELL_PRESETS.join(", ")
            )));
        }
        settings.command_shell = Some(shell.to_owned());
    }
    if let Some(value) = doc.get("updateEnabled") {
        let Some(flag) = value.as_bool() else {
            return Err(SettingsError("updateEnabled must be a boolean".to_owned()));
        };
        settings.update_enabled = Some(flag);
    }
    if let Some(value) = doc.get("daemon") {
        let Some(record) = as_record(value) else {
            return Err(SettingsError("daemon must be a mapping".to_owned()));
        };
        for key in record.keys() {
            if key != "listen"
                && key != "agentSandbox"
                && key != "backupKeep"
                && key != "backupSchedule"
            {
                return Err(SettingsError(format!(
                    "{key} is not a daemon setting openbutler knows (known: listen, agentSandbox, backupKeep, backupSchedule)"
                )));
            }
        }
        let mut listen = None;
        if let Some(value) = record.get("listen") {
            let Some(text) = value.as_str() else {
                return Err(SettingsError("daemon.listen must be a string".to_owned()));
            };
            parse_listen_target(text)
                .map_err(|error: ListenTargetError| SettingsError(error.to_string()))?;
            listen = Some(text.to_owned());
        }
        let mut agent_sandbox = None;
        if let Some(value) = record.get("agentSandbox") {
            let Some(flag) = value.as_bool() else {
                return Err(SettingsError(
                    "daemon.agentSandbox must be a boolean".to_owned(),
                ));
            };
            agent_sandbox = Some(flag);
        }
        let mut backup_keep = None;
        if let Some(value) = record.get("backupKeep") {
            let Some(count) = value.as_u64() else {
                return Err(SettingsError(
                    "daemon.backupKeep must be a whole number".to_owned(),
                ));
            };
            backup_keep = Some(count);
        }
        let mut backup_schedule = None;
        if let Some(value) = record.get("backupSchedule") {
            let Some(schedule) = as_record(value) else {
                return Err(SettingsError(
                    "daemon.backupSchedule must be a mapping".to_owned(),
                ));
            };
            for key in schedule.keys() {
                if key != "enabled" && key != "everySeconds" {
                    return Err(SettingsError(format!(
                        "{key} is not a daemon.backupSchedule setting openbutler knows (known: enabled, everySeconds)"
                    )));
                }
            }
            let Some(enabled) = schedule.get("enabled").and_then(Value::as_bool) else {
                return Err(SettingsError(
                    "daemon.backupSchedule.enabled must be a boolean".to_owned(),
                ));
            };
            let Some(every_seconds) = schedule.get("everySeconds").and_then(Value::as_u64) else {
                return Err(SettingsError(
                    "daemon.backupSchedule.everySeconds must be a whole number".to_owned(),
                ));
            };
            backup_schedule = Some(crate::settings::schema::BackupScheduleSettings {
                enabled,
                every_seconds,
            });
        }
        if listen.is_some()
            || agent_sandbox.is_some()
            || backup_keep.is_some()
            || backup_schedule.is_some()
        {
            settings.daemon = Some(DaemonSettings {
                listen,
                agent_sandbox,
                backup_keep,
                backup_schedule,
            });
        }
    }
    // Legacy `approvalMode` first: it maps onto the three axes
    // (behaviour preserved, danger never inherited), and the new
    // axis keys below win over it axis by axis.
    if let Some(value) = doc.get("approvalMode") {
        let Some(text) = value.as_str() else {
            return Err(SettingsError(
                "approvalMode must be workspace, ask, auto-review, or full-access".to_owned(),
            ));
        };
        let Some(triple) = PolicyTriple::from_legacy(text) else {
            return Err(SettingsError(
                "approvalMode must be workspace, ask, auto-review, or full-access".to_owned(),
            ));
        };
        settings.sandbox_mode = triple.sandbox_mode;
        settings.approval_policy = triple.approval_policy;
        settings.approvals_reviewer = triple.approvals_reviewer;
    }
    if let Some(value) = doc.get("sandboxMode") {
        let Some(text) = value.as_str() else {
            return Err(SettingsError(
                "sandboxMode must be read-only, workspace-write, or danger-full-access".to_owned(),
            ));
        };
        let Some(mode) = SandboxMode::parse(text) else {
            return Err(SettingsError(
                "sandboxMode must be read-only, workspace-write, or danger-full-access".to_owned(),
            ));
        };
        settings.sandbox_mode = mode;
    }
    if let Some(value) = doc.get("approvalPolicy") {
        let Some(policy) = parse_approval_policy(value) else {
            return Err(SettingsError(
                "approvalPolicy must be on-request, never, or granular".to_owned(),
            ));
        };
        settings.approval_policy = policy;
    }
    if let Some(value) = doc.get("approvalsReviewer") {
        let Some(text) = value.as_str() else {
            return Err(SettingsError(
                "approvalsReviewer must be user or auto-review".to_owned(),
            ));
        };
        let Some(reviewer) = ApprovalsReviewer::parse(text) else {
            return Err(SettingsError(
                "approvalsReviewer must be user or auto-review".to_owned(),
            ));
        };
        settings.approvals_reviewer = reviewer;
    }
    if let Some(value) = doc.get("autoReviewTimeoutSeconds") {
        settings.auto_review_timeout_seconds =
            Some(timeout_seconds(value, "autoReviewTimeoutSeconds")?);
    }
    if doc.contains_key("autoReviewProvider") || doc.contains_key("autoReviewModel") {
        let provider = doc.get("autoReviewProvider");
        let model = doc.get("autoReviewModel");
        match (provider, model) {
            (None, None) => {}
            (Some(Value::Null), _) | (_, Some(Value::Null)) => {
                settings.auto_review_provider = None;
                settings.auto_review_model = None;
            }
            _ => {
                let valid = |value: Option<&Value>| matches!(value, Some(Value::String(text)) if !text.trim().is_empty());
                if !(valid(provider) && valid(model)) {
                    return Err(SettingsError(
                        "autoReviewProvider and autoReviewModel must both be non-empty strings, or both omitted."
                            .to_owned(),
                    ));
                }
                settings.auto_review_provider = Some(
                    provider
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .to_owned(),
                );
                settings.auto_review_model = Some(
                    model
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .to_owned(),
                );
            }
        }
    }
    if let Some(value) = doc.get("roles") {
        settings.roles = parse_roles(value)?;
    }
    if let Some(value) = doc.get("approvalTimeoutSeconds") {
        settings.approval_timeout_seconds = Some(timeout_seconds(value, "approvalTimeoutSeconds")?);
    }

    if let Some(value) = doc.get("trustedPaths") {
        settings.trusted_paths = Some(string_array(value, "trustedPaths")?);
    }
    if let Some(value) = doc.get("custodian") {
        settings.custodian = Some(parse_custodian_settings(value)?);
    }

    // Read-time ingestion of the single-purpose fields written before roles
    // existed: from parse on there is one place every reader consults.
    if settings
        .roles
        .as_ref()
        .is_none_or(|roles| !roles.contains_key("review"))
        && settings.auto_review_provider.is_some()
        && settings.auto_review_model.is_some()
    {
        let roles = settings.roles.get_or_insert_with(BTreeMap::new);
        roles.insert(
            "review".to_owned(),
            RoleBinding {
                provider: settings.auto_review_provider.clone().unwrap_or_default(),
                model: settings.auto_review_model.clone().unwrap_or_default(),
            },
        );
    }
    if settings
        .roles
        .as_ref()
        .is_none_or(|roles| !roles.contains_key("custodian"))
        && let (Some(provider), Some(model)) = (
            settings
                .custodian
                .as_ref()
                .and_then(|c| c.provider.as_ref()),
            settings.custodian.as_ref().and_then(|c| c.model.as_ref()),
        )
    {
        let roles = settings.roles.get_or_insert_with(BTreeMap::new);
        roles.insert(
            "custodian".to_owned(),
            RoleBinding {
                provider: provider.clone(),
                model: model.clone(),
            },
        );
    }

    Ok(settings)
}

/// The `approvalPolicy` value: a unit spelling (`on-request` /
/// `never`), or the granular object — one `granular` key whose
/// categories are the closed five, each a boolean and each present.
fn parse_approval_policy(value: &Value) -> Option<ApprovalPolicy> {
    if let Some(text) = value.as_str() {
        return ApprovalPolicy::parse(text);
    }
    let record = as_record(value)?;
    if record.len() != 1 {
        return None;
    }
    let categories = as_record(record.get("granular")?)?;
    let category = |name: &str| categories.get(name).and_then(Value::as_bool);
    let granular = GranularPolicy {
        sandbox_approval: category("sandboxApproval")?,
        rules: category("rules")?,
        mcp: category("mcp")?,
        request_permissions: category("requestPermissions")?,
        skill_scripts: category("skillScripts")?,
    };
    let closed = categories.len() == 5
        && [
            "sandboxApproval",
            "rules",
            "mcp",
            "requestPermissions",
            "skillScripts",
        ]
        .iter()
        .all(|name| categories.contains_key(*name));
    closed.then_some(ApprovalPolicy::Granular(granular))
}
