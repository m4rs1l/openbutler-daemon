//! Moved from settings/schema.rs by the split (see dispatch-style refactor notes).
use std::collections::BTreeMap;

use super::{
    ApprovalMode, CustodianSettings, McpServerState, ProviderState, RoleBinding, TelegramSettings,
    Theme,
};
/// The persisted settings document — the store every load/save moves.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsStore {
    pub providers: BTreeMap<String, ProviderState>,
    pub mcp_servers: BTreeMap<String, McpServerState>,
    pub provider_order: Vec<String>,
    pub default_provider: String,
    pub default_model: String,
    pub reasoning: Option<String>,
    pub show_reasoning: Option<bool>,
    pub theme: Option<Theme>,
    pub approval_mode: ApprovalMode,
    pub auto_review_timeout_seconds: Option<u64>,
    pub auto_review_provider: Option<String>,
    pub auto_review_model: Option<String>,
    pub roles: Option<BTreeMap<String, RoleBinding>>,
    pub approval_timeout_seconds: Option<u64>,
    /// Paths an outside command may touch without asking (the
    /// exception list for the outside layer - never the boundary).
    pub trusted_paths: Option<Vec<String>>,
    pub command_shell: Option<String>,
    /// The update retrieval switch; `None` is on (the default).
    pub update_enabled: Option<bool>,

    pub daemon: Option<DaemonSettings>,
    pub telegram: Option<TelegramSettings>,
    pub custodian: Option<CustodianSettings>,
}

/// The daemon machine's own settings section: the saved remote
/// listener and the agent computer feature switch. The listener is
/// validated by the same rule the daemon binds by; the agent
/// computer setting is the admin's on/off for the per-account
/// containers (absent = off).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
/// The `settings.yaml` file shape (daemon section plus the store).
pub struct DaemonSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen: Option<String>,
    #[serde(
        rename = "agentSandbox",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_sandbox: Option<bool>,
    #[serde(
        rename = "backupKeep",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub backup_keep: Option<u64>,
    #[serde(
        rename = "backupSchedule",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub backup_schedule: Option<BackupScheduleSettings>,
}

/// The automatic snapshot switch: on/off plus the interval between
/// scheduled snapshots, in seconds (the daemon validates the range
/// when the setting is written; the file shape only carries facts).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct BackupScheduleSettings {
    pub enabled: bool,
    #[serde(rename = "everySeconds")]
    pub every_seconds: u64,
}

/// The empty machine: no providers, no MCP servers, folder-scoped approval.
pub fn default_settings() -> SettingsStore {
    SettingsStore {
        providers: BTreeMap::new(),
        mcp_servers: BTreeMap::new(),
        provider_order: Vec::new(),
        default_provider: String::new(),
        default_model: String::new(),
        reasoning: None,
        show_reasoning: None,
        theme: None,
        approval_mode: ApprovalMode::Workspace,
        auto_review_timeout_seconds: None,
        auto_review_provider: None,
        auto_review_model: None,
        roles: None,
        approval_timeout_seconds: None,
        trusted_paths: None,
        command_shell: None,
        update_enabled: None,

        daemon: None,
        telegram: None,
        custodian: None,
    }
}
