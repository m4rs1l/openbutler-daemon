//! Moved from settings/schema.rs by the split (see dispatch-style refactor notes).

use super::keys::SHELL_PRESETS;
/// `theme`: light or dark (the store's display preference).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Theme {
    Dark,
    Light,
    System,
}

impl Theme {
    /// The stored wire spelling (`light`/`dark`).
    pub fn as_str(self) -> &'static str {
        match self {
            Theme::Dark => "Dark",
            Theme::Light => "Light",
            Theme::System => "System",
        }
    }
}

/// `sandboxMode`: the technical execution boundary a session runs
/// inside — where commands and file tools may write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SandboxMode {
    ReadOnly,
    #[default]
    WorkspaceWrite,
    DangerFullAccess,
}

impl SandboxMode {
    /// The stored wire spelling of the axis.
    pub fn as_str(self) -> &'static str {
        match self {
            SandboxMode::ReadOnly => "read-only",
            SandboxMode::WorkspaceWrite => "workspace-write",
            SandboxMode::DangerFullAccess => "danger-full-access",
        }
    }

    /// Parses a stored/wire spelling; nothing is coerced.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "read-only" => Some(SandboxMode::ReadOnly),
            "workspace-write" => Some(SandboxMode::WorkspaceWrite),
            "danger-full-access" => Some(SandboxMode::DangerFullAccess),
            _ => None,
        }
    }
}

/// Per-category prompt switches for the granular approval policy:
/// `true` lets that prompt category surface, `false` auto-rejects
/// it. Every category is present; the default surfaces all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GranularPolicy {
    pub sandbox_approval: bool,
    pub rules: bool,
    pub mcp: bool,
    pub request_permissions: bool,
    pub skill_scripts: bool,
}

impl Default for GranularPolicy {
    fn default() -> Self {
        Self {
            sandbox_approval: true,
            rules: true,
            mcp: true,
            request_permissions: true,
            skill_scripts: true,
        }
    }
}

/// `approvalPolicy`: when the agent must stop and ask. The granular
/// variant carries one switch per prompt category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApprovalPolicy {
    #[default]
    OnRequest,
    Never,
    Granular(GranularPolicy),
}

impl ApprovalPolicy {
    /// The stored wire spelling of the axis (`granular` names the
    /// object form; the categories travel beside it).
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalPolicy::OnRequest => "on-request",
            ApprovalPolicy::Never => "never",
            ApprovalPolicy::Granular(_) => "granular",
        }
    }

    /// Parses a unit spelling; `granular` needs its object and is
    /// refused here — the settings parser owns that shape.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "on-request" => Some(ApprovalPolicy::OnRequest),
            "never" => Some(ApprovalPolicy::Never),
            _ => None,
        }
    }
}

/// `approvalsReviewer`: who answers when a prompt surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApprovalsReviewer {
    #[default]
    User,
    AutoReview,
}

impl ApprovalsReviewer {
    /// The stored wire spelling of the axis.
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalsReviewer::User => "user",
            ApprovalsReviewer::AutoReview => "auto-review",
        }
    }

    /// Parses a stored/wire spelling; nothing is coerced.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "user" => Some(ApprovalsReviewer::User),
            "auto-review" => Some(ApprovalsReviewer::AutoReview),
            _ => None,
        }
    }
}

/// The resolved policy triple for one session: the sandbox
/// boundary, when prompts surface, and who answers them. Host and
/// account values only seed new sessions; a session's own stamp
/// always wins, and no axis is ever clamped by another layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolicyTriple {
    pub sandbox_mode: SandboxMode,
    pub approval_policy: ApprovalPolicy,
    pub approvals_reviewer: ApprovalsReviewer,
}

impl Default for PolicyTriple {
    fn default() -> Self {
        Self {
            sandbox_mode: SandboxMode::WorkspaceWrite,
            approval_policy: ApprovalPolicy::OnRequest,
            approvals_reviewer: ApprovalsReviewer::User,
        }
    }
}

impl PolicyTriple {
    /// The legacy `workspace` (and its `ask` ancestor) preset.
    pub const WORKSPACE: Self = Self {
        sandbox_mode: SandboxMode::WorkspaceWrite,
        approval_policy: ApprovalPolicy::OnRequest,
        approvals_reviewer: ApprovalsReviewer::User,
    };

    /// The legacy `auto-review` preset.
    pub const AUTO_REVIEW: Self = Self {
        sandbox_mode: SandboxMode::WorkspaceWrite,
        approval_policy: ApprovalPolicy::OnRequest,
        approvals_reviewer: ApprovalsReviewer::AutoReview,
    };

    /// The legacy `full-access` preset: workspace-write with no
    /// prompts — never danger, which is an explicit new choice.
    pub const FULL_ACCESS: Self = Self {
        sandbox_mode: SandboxMode::WorkspaceWrite,
        approval_policy: ApprovalPolicy::Never,
        approvals_reviewer: ApprovalsReviewer::User,
    };

    /// Maps one legacy `approvalMode` spelling to its triple,
    /// preserving the old behaviour exactly (`ask` included).
    pub fn from_legacy(text: &str) -> Option<Self> {
        match text {
            "workspace" | "ask" => Some(Self::WORKSPACE),
            "auto-review" => Some(Self::AUTO_REVIEW),
            "full-access" => Some(Self::FULL_ACCESS),
            _ => None,
        }
    }
}

/// One layer's policy axes, each independently optional: the
/// account seed on the `users` row and a session stamp on the
/// record both land here, and resolution applies them axis by
/// axis over the layer below.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PolicySeed {
    pub sandbox_mode: Option<SandboxMode>,
    pub approval_policy: Option<ApprovalPolicy>,
    pub approvals_reviewer: Option<ApprovalsReviewer>,
}

impl PolicySeed {
    /// Whether no axis speaks.
    pub fn is_empty(self) -> bool {
        self.sandbox_mode.is_none()
            && self.approval_policy.is_none()
            && self.approvals_reviewer.is_none()
    }

    /// This layer over `base`: present axes replace, absent axes
    /// keep the lower layer's value. There is no clamp.
    pub fn apply_over(self, base: PolicyTriple) -> PolicyTriple {
        PolicyTriple {
            sandbox_mode: self.sandbox_mode.unwrap_or(base.sandbox_mode),
            approval_policy: self.approval_policy.unwrap_or(base.approval_policy),
            approvals_reviewer: self.approvals_reviewer.unwrap_or(base.approvals_reviewer),
        }
    }
}

// --- Protocol conversions -------------------------------------------------
//
// The wire types live in openbutler-protocol; the daemon's stored
// types above mirror them spelling for spelling. These conversions
// are the only bridge, stated once per axis.

impl From<SandboxMode> for openbutler_protocol::runtime::SandboxMode {
    fn from(value: SandboxMode) -> Self {
        match value {
            SandboxMode::ReadOnly => Self::ReadOnly,
            SandboxMode::WorkspaceWrite => Self::WorkspaceWrite,
            SandboxMode::DangerFullAccess => Self::DangerFullAccess,
        }
    }
}

impl From<openbutler_protocol::runtime::SandboxMode> for SandboxMode {
    fn from(value: openbutler_protocol::runtime::SandboxMode) -> Self {
        match value {
            openbutler_protocol::runtime::SandboxMode::ReadOnly => Self::ReadOnly,
            openbutler_protocol::runtime::SandboxMode::WorkspaceWrite => Self::WorkspaceWrite,
            openbutler_protocol::runtime::SandboxMode::DangerFullAccess => Self::DangerFullAccess,
        }
    }
}

impl From<GranularPolicy> for openbutler_protocol::runtime::GranularPolicy {
    fn from(value: GranularPolicy) -> Self {
        Self {
            sandbox_approval: value.sandbox_approval,
            rules: value.rules,
            mcp: value.mcp,
            request_permissions: value.request_permissions,
            skill_scripts: value.skill_scripts,
        }
    }
}

impl From<openbutler_protocol::runtime::GranularPolicy> for GranularPolicy {
    fn from(value: openbutler_protocol::runtime::GranularPolicy) -> Self {
        Self {
            sandbox_approval: value.sandbox_approval,
            rules: value.rules,
            mcp: value.mcp,
            request_permissions: value.request_permissions,
            skill_scripts: value.skill_scripts,
        }
    }
}

impl From<ApprovalPolicy> for openbutler_protocol::runtime::ApprovalPolicy {
    fn from(value: ApprovalPolicy) -> Self {
        match value {
            ApprovalPolicy::OnRequest => Self::OnRequest,
            ApprovalPolicy::Never => Self::Never,
            ApprovalPolicy::Granular(granular) => Self::Granular(granular.into()),
        }
    }
}

impl From<openbutler_protocol::runtime::ApprovalPolicy> for ApprovalPolicy {
    fn from(value: openbutler_protocol::runtime::ApprovalPolicy) -> Self {
        match value {
            openbutler_protocol::runtime::ApprovalPolicy::OnRequest => Self::OnRequest,
            openbutler_protocol::runtime::ApprovalPolicy::Never => Self::Never,
            openbutler_protocol::runtime::ApprovalPolicy::Granular(granular) => {
                Self::Granular(granular.into())
            }
        }
    }
}

impl From<ApprovalsReviewer> for openbutler_protocol::runtime::ApprovalsReviewer {
    fn from(value: ApprovalsReviewer) -> Self {
        match value {
            ApprovalsReviewer::User => Self::User,
            ApprovalsReviewer::AutoReview => Self::AutoReview,
        }
    }
}

impl From<openbutler_protocol::runtime::ApprovalsReviewer> for ApprovalsReviewer {
    fn from(value: openbutler_protocol::runtime::ApprovalsReviewer) -> Self {
        match value {
            openbutler_protocol::runtime::ApprovalsReviewer::User => Self::User,
            openbutler_protocol::runtime::ApprovalsReviewer::AutoReview => Self::AutoReview,
        }
    }
}

/// `/^[A-Za-z0-9:_-]{1,128}$/` — a model variant id.
pub(super) fn is_variant_id(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= 128
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, ':' | '_' | '-'))
}

/// A preset name or anything path-shaped.
pub(super) fn is_shell_setting_value(value: &str) -> bool {
    SHELL_PRESETS.contains(&value) || value.contains('/') || value.contains('\\')
}
