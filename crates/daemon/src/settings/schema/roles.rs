//! Moved from settings/schema.rs by the split (see dispatch-style refactor notes).
use std::collections::BTreeMap;

use serde_json::Value;

use super::SettingsError;
use crate::shape::as_record;

/// Worker caps of the custodian, filled per field when the block is present.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
/// `workerCaps`: per-worker tool grants (what a spawn may use).
pub struct WorkerCaps {
    pub per_session: u64,
    pub per_worker_parent: u64,
    pub per_machine: u64,
    pub depth: u64,
}

/// The head's settings, validated where they are read: a wrong value is
/// refused by name and range instead of silently becoming the default.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
/// `custodian`: the machine custodian's model and identity settings.
pub struct CustodianSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_limit_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_line: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_turn_gap_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_caps: Option<WorkerCaps>,
}

/// A role → provider/model binding; whole pairs only.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
/// `roleBindings.*`: a named model role bound to provider/model.
pub struct RoleBinding {
    pub provider: String,
    pub model: String,
}

pub fn parse_roles(value: &Value) -> Result<Option<BTreeMap<String, RoleBinding>>, SettingsError> {
    if value.is_null() {
        return Ok(None);
    }
    let Some(record) = as_record(value) else {
        return Err(SettingsError(
            "roles must be a mapping of role name to a { provider, model } pair.".to_owned(),
        ));
    };
    let mut roles = BTreeMap::new();
    for (role, raw) in record {
        if raw.is_null() {
            continue;
        }
        let Some(pair) = as_record(raw) else {
            return Err(SettingsError(format!(
                "roles.{role} must be a {{ provider, model }} pair."
            )));
        };
        let provider = pair.get("provider");
        let model = pair.get("model");
        if provider.is_none_or(Value::is_null) && model.is_none_or(Value::is_null) {
            continue;
        }
        let (Some(Value::String(provider)), Some(Value::String(model))) = (provider, model) else {
            return Err(SettingsError(format!(
                "roles.{role}.provider and roles.{role}.model must both be non-empty strings, or the role must be omitted."
            )));
        };
        if provider.trim().is_empty() || model.trim().is_empty() {
            return Err(SettingsError(format!(
                "roles.{role}.provider and roles.{role}.model must both be non-empty strings, or the role must be omitted."
            )));
        }
        roles.insert(
            role.clone(),
            RoleBinding {
                provider: provider.trim().to_owned(),
                model: model.trim().to_owned(),
            },
        );
    }
    Ok((!roles.is_empty()).then_some(roles))
}
