//! Moved from settings/schema.rs by the split (see dispatch-style refactor notes).
use std::collections::BTreeMap;

use super::{
    ApprovalPolicy, ApprovalsReviewer, CustodianSettings, PolicyTriple, ProviderState, RoleBinding,
    SandboxMode, Theme,
};
/// The persisted settings document — the store every load/save moves.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsStore {
    pub providers: BTreeMap<String, ProviderState>,
    pub provider_order: Vec<String>,
    pub reasoning: Option<String>,
    pub show_reasoning: Option<bool>,
    pub theme: Option<Theme>,
    /// The host seed axes: the template a new session stamps (over
    /// the built-ins, under its account seed). Never a ceiling — a
    /// session stamp always wins over these.
    pub sandbox_mode: SandboxMode,
    pub approval_policy: ApprovalPolicy,
    pub approvals_reviewer: ApprovalsReviewer,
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

impl SettingsStore {
    /// The host seed triple this store templates new sessions with.
    pub fn policy_triple(&self) -> PolicyTriple {
        PolicyTriple {
            sandbox_mode: self.sandbox_mode,
            approval_policy: self.approval_policy,
            approvals_reviewer: self.approvals_reviewer,
        }
    }
}

/// The empty machine: no providers, folder-scoped approval.
pub fn default_settings() -> SettingsStore {
    SettingsStore {
        providers: BTreeMap::new(),
        provider_order: Vec::new(),
        reasoning: None,
        show_reasoning: None,
        theme: None,
        sandbox_mode: SandboxMode::WorkspaceWrite,
        approval_policy: ApprovalPolicy::OnRequest,
        approvals_reviewer: ApprovalsReviewer::User,
        auto_review_timeout_seconds: None,
        auto_review_provider: None,
        auto_review_model: None,
        roles: None,
        approval_timeout_seconds: None,
        trusted_paths: None,
        command_shell: None,
        update_enabled: None,

        daemon: None,
        custodian: None,
    }
}
