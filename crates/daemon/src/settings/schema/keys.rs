//! Moved from settings/schema.rs by the split (see dispatch-style refactor notes).
/// Top-level keys a settings document may carry (25, insertion order).
pub const KNOWN_KEYS: [&str; 25] = [
    "providers",
    "providerOrder",
    "reasoning",
    "showReasoning",
    "theme",
    // Legacy single-axis mode: still parsed (mapped onto the three
    // axes below, which win over it) so a file written by an older
    // build loads; the next save drops it and writes the axes.
    "approvalMode",
    "sandboxMode",
    "approvalPolicy",
    "approvalsReviewer",
    "autoReviewTimeoutSeconds",
    "autoReviewProvider",
    "autoReviewModel",
    "roles",
    "approvalTimeoutSeconds",
    "commandShell",
    "trustedPaths",
    "updateEnabled",
    // Removed from the product: the default workspace is gone. The key stays
    // known so a file written by an older build still loads, and the next save
    // drops it (the parser no longer reads it).
    "defaultWorkspaceRoot",
    "daemon",
    // Removed from the product: the team feature is gone. The key stays
    // known so a file written by an older build still loads, and the
    // next save drops it (the parser no longer reads it).
    "team",
    // Removed from the product: there is no telegram service. The key
    // stays known so a file written by an older build still loads, and
    // the next save drops it (the parser no longer reads it).
    "telegram",
    // Removed from the product: MCP definitions are per-account files
    // (accounts/<id>/mcp.yaml) now. The key stays known so a legacy
    // global set still loads; boot migration moves or drops it.
    "mcpServers",
    // Removed from the product: there is no default provider or model.
    // The keys stay known so files written by older builds still load;
    // the parser no longer reads them and the next save drops them.
    "defaultProvider",
    "defaultModel",
    "custodian",
];

/// Fields one provider entry may carry (11).
pub const KNOWN_PROVIDER_KEYS: [&str; 11] = [
    "enabled",
    "keys",
    "keySlots",
    "models",
    "url",
    "npm",
    "options",
    "routing",
    "modelRouting",
    "payload",
    "modelSpecs",
];

/// Top-level keys `config.yaml` may carry — secrets only, nothing else.
/// `teamTicket` and `modal` stay listed although the features left the
/// product: a legacy document carrying them must still parse (the
/// removed-key rule), the values are ignored.
pub const KNOWN_SECRET_KEYS: [&str; 3] = ["providers", "teamTicket", "modal"];

/// Every accepted non-path value of `commandShell`.
pub const SHELL_PRESETS: [&str; 9] = [
    "auto",
    "pwsh",
    "powershell",
    "cmd",
    "git-bash",
    "wsl",
    "bash",
    "zsh",
    "sh",
];

pub(super) const KNOWN_PROVIDER_SECRET_KEYS: [&str; 1] = ["keys"];
pub(super) const CUSTODIAN_KEYS: [&str; 6] = [
    "provider",
    "model",
    "contextLimitTokens",
    "reportLine",
    "reportTurnGapSeconds",
    "workerCaps",
];
pub(super) const CUSTODIAN_WORKER_CAP_KEYS: [&str; 4] =
    ["perSession", "perWorkerParent", "perMachine", "depth"];
pub(super) const MODEL_SPEC_KEYS: [&str; 5] = ["name", "context", "output", "reasoning", "payload"];

pub(super) const CUSTODIAN_CONTEXT_LIMIT_RANGE: (u64, u64) = (10_000, 2_000_000);
pub(super) const CUSTODIAN_REPORT_GAP_RANGE: (u64, u64) = (0, 3_600);

// --- Value helpers -----------------------------------------------------------

pub(super) fn known(keys: &[&str]) -> String {
    keys.join(", ")
}
