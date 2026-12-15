//! The runtime half of the system prompt: fills `SystemPromptContext`
//! from disk and settings for one session, then assembles the frozen
//! prompt around it.
//!
//! Sources: legacy `src/agent.ts` L48-L127 (`buildAgentSystem`
//! composition), L144 (`memoryProfileAvailability`). Prompt building
//! never performs hidden I/O beyond the reads documented here.

use std::path::PathBuf;

use super::memory::{
    MEMORY_USER_CONTEXT_MAX_BYTES, memory_paths, profile_availability, read_memory_file,
    read_memory_index, scratch_root, truncation_notice,
};
use super::prompt::{
    AGENT_BASE, AgentBase, CUSTODIAN_BASE, PromptRole, SystemPromptContext, WORKER_BASE,
    build_agent_system,
};
use super::skills::{discover_skills, format_skill_index, openbutler_skill_dir, skill_roots};

/// Everything the prompt reads from outside its own text. The runtime
/// owns these values; the struct only carries them in.
#[derive(Debug, Clone)]
/// The live paths a prompt assembly reads (roots, home).
pub struct PromptEnvironment {
    pub data_root: PathBuf,
    pub workspace_root: PathBuf,
    pub home: PathBuf,
    pub codex_home: Option<PathBuf>,
    pub builtin_skill_dir: Option<PathBuf>,
}

/// The role's own base (legacy's `base` argument: one layer owns its
/// instructions instead of layering on another).
fn base_for(role: PromptRole) -> AgentBase {
    match role {
        PromptRole::Agent => AGENT_BASE,
        PromptRole::Custodian => CUSTODIAN_BASE,
        PromptRole::Worker => WORKER_BASE,
    }
}

/// Fills the context struct from disk — the seam the assembly fills.
/// Unexpected I/O while discovering skills bubbles (the source throws);
/// the memory reads load empty on failure by design.
pub fn build_context(env: &PromptEnvironment) -> Result<SystemPromptContext, std::io::Error> {
    let paths = memory_paths(&env.data_root, &env.workspace_root);
    let memory_index = read_memory_index(&paths.index_file);

    let preferences = read_memory_file(&paths.preferences_file, MEMORY_USER_CONTEXT_MAX_BYTES);
    let profile = read_memory_file(&paths.user_file, MEMORY_USER_CONTEXT_MAX_BYTES);
    let preferences_availability =
        profile_availability(&paths.preferences_file, &paths.root, Some(&preferences));
    let user_availability = profile_availability(&paths.user_file, &paths.root, Some(&profile));

    // Legacy: filter empty parts, append the notice to a cut part, join
    // with a blank line; nothing left means the section is omitted.
    let loaded_parts: Vec<String> = [preferences, profile]
        .into_iter()
        .filter(|part| !part.text.is_empty())
        .map(|part| {
            if part.truncated {
                format!("{}\n\n{}", part.text, truncation_notice(&part))
            } else {
                part.text
            }
        })
        .collect();
    let loaded_user_context = if loaded_parts.is_empty() {
        None
    } else {
        Some(loaded_parts.join("\n\n"))
    };

    let roots = skill_roots(
        &env.data_root,
        &env.home,
        env.codex_home.as_deref(),
        env.builtin_skill_dir.clone(),
    );
    let skills = discover_skills(&roots)?;
    let skill_index = format_skill_index(&skills);

    Ok(SystemPromptContext {
        openbutler_skill_dir: openbutler_skill_dir(&env.data_root).display().to_string(),

        memory_root: paths.root.display().to_string(),
        index_file: paths.index_file.display().to_string(),
        preferences_file: paths.preferences_file.display().to_string(),
        preferences_availability,
        user_file: paths.user_file.display().to_string(),
        user_availability,
        topics_directory: paths.topics_directory.display().to_string(),
        areas_directory: paths.areas_directory.display().to_string(),
        workspace_file: paths.workspace_file.display().to_string(),
        workspace_availability: profile_availability(&paths.workspace_file, &paths.root, None),
        workspace_root: env.workspace_root.display().to_string(),
        scratch_root: scratch_root().display().to_string(),
        config_path: crate::settings::config_path(&env.data_root)
            .display()
            .to_string(),
        memory_index: (!memory_index.is_empty()).then_some(memory_index),
        skill_index: (!skill_index.is_empty()).then_some(skill_index),
        loaded_user_context,
    })
}

/// The frozen system prompt for one session: the role's instructions
/// wrapped with everything `build_context` read. `Ok(None)` means the
/// assembly refused (marker counts must match — impossible unless a
/// template changed under the code).
pub fn build_system(
    role: PromptRole,
    env: &PromptEnvironment,
) -> Result<Option<String>, std::io::Error> {
    let context = build_context(env)?;
    Ok(build_agent_system(base_for(role), &context))
}

/// Builds the turn dispatch hands to the executor: the system assembled
/// from disk, the provider resolved by the caller, and the chat's
/// workspace travelling alongside for the model-only label.
pub struct TurnInputs<'a> {
    pub meta: &'a openbutler_protocol::session::SessionMeta,
    pub workspace_root: Option<String>,
    pub provider_url: Option<String>,
    pub provider_api_key: Option<String>,
    /// The sidecar's wire identity, already resolved from the provider's npm.
    pub provider_key: String,
    pub home: Option<&'a std::path::Path>,
    pub source: openbutler_protocol::entry::UserEntrySource,
    pub text: String,
    pub images: Vec<super::QueuedImage>,
    /// The resolved policy triple and shell setting from settings
    /// at the turn boundary — the tool gate and the catalog
    /// description both read them off the request, never off a
    /// hidden load.
    pub policy: crate::settings::PolicyTriple,
    pub command_shell: Option<String>,
    /// The manual-approval wait (settings `approvalTimeoutSeconds`).
    pub approval_timeout_seconds: Option<u64>,
}

/// Builds the turn request: system prompt plus provider binding.
pub fn prepare_turn(
    data_dir: &std::path::Path,
    inputs: TurnInputs<'_>,
) -> Result<super::TurnRequest, String> {
    let TurnInputs {
        meta,
        workspace_root,
        provider_url,
        provider_api_key,
        provider_key,
        home,
        source,
        text,
        images,
        policy,
        command_shell,
        approval_timeout_seconds,
    } = inputs;
    let system = build_turn_system(data_dir, workspace_root.as_deref(), home)?;
    Ok(super::TurnRequest {
        text,
        source,
        provider_key,
        provider_url,
        provider_api_key,
        model: meta.model_id.clone(),
        system,
        workspace_root,
        images,
        attachments: Vec::new(),
        policy,
        command_shell,
        approval_timeout_seconds,
    })
}

/// The agent prompt from live context — one assembly for the turn and
/// for `session.compact`, which must share it or the two would drift
/// (the source's frozen prompt is one string for both requests).
pub(crate) fn build_turn_system(
    data_dir: &std::path::Path,
    workspace_root: Option<&str>,
    home: Option<&std::path::Path>,
) -> Result<Option<String>, String> {
    let home = home
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(default_home);
    // The label travels only when a workspace is known; without a
    // selection the turn runs in the sandbox, so the assembly's root
    // is the container's own (a sandboxless install refuses the tool
    // call long before this text matters).
    let env_workspace = workspace_root
        .map(str::to_owned)
        .unwrap_or_else(|| crate::sandbox::WORKSPACE_TARGET.to_owned());
    let env = PromptEnvironment {
        data_root: data_dir.to_path_buf(),
        workspace_root: PathBuf::from(env_workspace),
        home,
        codex_home: None,
        builtin_skill_dir: None,
    };
    build_system(PromptRole::Agent, &env).map_err(|error| error.to_string())
}

/// Everything a turn (or a compaction) resolves from live settings:
/// provider transport, the provider secret, the workspace, and the
/// policy trio. Settings are the single read authority; the second
/// consumer is the compaction engine, which must share this resolution
/// or the two would drift.
pub struct TurnContext {
    pub provider_url: Option<String>,
    pub provider_api_key: Option<String>,
    /// The sidecar's wire identity (an npm family), never the catalog id.
    pub provider_key: String,
    pub workspace_root: Option<String>,
    pub policy: crate::settings::PolicyTriple,
    pub command_shell: Option<String>,
    pub approval_timeout_seconds: Option<u64>,
}

/// Resolve the settings half of a request: live settings first (the
/// guard drops before the secret read, like the source), then the
/// provider key from the credential store.
pub fn resolve_turn_context(
    host: &crate::dispatch::Host,
    data_dir: &std::path::Path,
    meta: &openbutler_protocol::session::SessionMeta,
) -> Result<TurnContext, String> {
    let settings = host.settings();
    let loaded = settings
        .as_ref()
        .ok_or_else(|| "settings are not loaded".to_owned())?;
    let provider_state = loaded.store.providers.get(&meta.provider_id);
    let provider_configured = provider_state.is_some();
    let provider_url = provider_state.and_then(|provider| provider.url.clone());
    // The wire identity is the npm family the catalog recorded, never
    // the catalog's own id: a `stepfun-ai` entry is `openai-compatible`
    // to the sidecar, and `test-provider` is `gateway`.
    let provider_key = sidecar_provider_key(
        provider_state.and_then(|provider| provider.npm.as_deref()),
        &meta.provider_id,
    );
    let workspace_root = meta.workspace_root.clone();
    // The effective triple resolves per axis: session stamp over
    // account seed over host seed over the built-ins. Nothing is
    // clamped — the stamp always wins.
    let policy = resolve_policy(loaded.store.policy_triple(), data_dir, meta);
    let command_shell = loaded.store.command_shell.clone();
    let approval_timeout_seconds = loaded.store.approval_timeout_seconds;
    drop(settings);
    // The credential store is the read source; config.yaml stopped
    // being one the moment the switch landed (the migration backfills
    // every unmigrated install at boot).
    let provider_api_key = crate::keys::backend(data_dir)
        .get(&crate::keys::account::provider_key(&meta.provider_id, 0))
        .map_err(|error| error.to_string())?;
    // No key in the store for a real provider pick: say so here,
    // with the remedy, instead of letting the turn fail later at
    // the provider with a raw auth error. An empty provider id is
    // an internal keyless flow (scheduled background sessions
    // before a model pick) and keeps its pass-through. A
    // store-only key (the store is the authority) still counts.
    if provider_api_key.is_none() && !meta.provider_id.is_empty() {
        return Err(if provider_configured {
            format!(
                "No API key is configured for `{}`. Add one with: openbutler keys add {}",
                meta.provider_id, meta.provider_id
            )
        } else {
            format!(
                "No provider is configured for `{}`. Add one with: openbutler keys add {}",
                meta.provider_id, meta.provider_id
            )
        });
    }
    Ok(TurnContext {
        provider_url,
        provider_api_key,
        provider_key,
        workspace_root,
        policy,
        command_shell,
        approval_timeout_seconds,
    })
}

/// The session stamp on a record, as daemon axes: a present axis
/// always wins over the seeds; an absent one resolves below.
pub(crate) fn stamp_seed(
    meta: &openbutler_protocol::session::SessionMeta,
) -> crate::settings::PolicySeed {
    crate::settings::PolicySeed {
        sandbox_mode: meta.sandbox_mode.map(crate::settings::SandboxMode::from),
        approval_policy: meta
            .approval_policy
            .map(crate::settings::ApprovalPolicy::from),
        approvals_reviewer: meta
            .approvals_reviewer
            .map(crate::settings::ApprovalsReviewer::from),
    }
}

/// Per-axis resolution, the one rule every surface shares: the
/// session stamp over the account seed over the host seed over the
/// built-in defaults. `host_seed` is the live host triple; the
/// account seed is the session owner's stored axes.
pub fn resolve_policy(
    host_seed: crate::settings::PolicyTriple,
    data_dir: &std::path::Path,
    meta: &openbutler_protocol::session::SessionMeta,
) -> crate::settings::PolicyTriple {
    let owner = crate::store::sessions::owner_of(data_dir, &meta.id);
    let account_seed = if owner.is_empty() {
        crate::settings::PolicySeed::default()
    } else {
        crate::auth::UserStore::new(data_dir)
            .policy_seed(&owner)
            .unwrap_or_default()
    };
    stamp_seed(meta).apply_over(account_seed.apply_over(host_seed))
}

/// The seed triple a fresh session stamps at creation: the owner's
/// account seed over the host seed read from disk, over the
/// built-ins. Used by the one draft-creation site, so every fresh
/// chat carries its resolved seeds as its own stamp from birth.
pub(crate) fn seed_triple_for(
    data_dir: &std::path::Path,
    owner_user_id: &str,
) -> crate::settings::PolicyTriple {
    let host_seed = crate::settings::load_settings(data_dir)
        .map(|loaded| loaded.store.policy_triple())
        .unwrap_or_default();
    let account_seed = if owner_user_id.is_empty() {
        crate::settings::PolicySeed::default()
    } else {
        crate::auth::UserStore::new(data_dir)
            .policy_seed(owner_user_id)
            .unwrap_or_default()
    };
    account_seed.apply_over(host_seed)
}

/// The compaction budget for one session: the record's own window
/// first, then the model's declared specs (source
/// `stateContextWindowTokens`, L562 — a chat's recorded window wins,
/// so a stale or absent field cannot re-tune it silently the other
/// way). Settings only — no secrets — so a step boundary never reads
/// the disk. Returns `(window, output)` as token counts.
pub(crate) fn compaction_budget(
    host: &crate::dispatch::Host,
    meta: &openbutler_protocol::session::SessionMeta,
) -> (Option<i64>, Option<i64>) {
    let settings = host.settings();
    let Some(loaded) = settings.as_ref() else {
        return (meta.context_window_tokens, None);
    };
    let specs = loaded
        .store
        .providers
        .get(&meta.provider_id)
        .and_then(|provider| provider.model_specs.as_ref())
        .and_then(|specs| specs.get(&meta.model_id));
    let window = meta.context_window_tokens.or_else(|| {
        specs
            .and_then(|spec| spec.context)
            .map(|value| value as i64)
    });
    let output = specs.and_then(|spec| spec.output).map(|value| value as i64);
    (window, output)
}

/// The user's home the way the source resolves it: the one resolver lives in
/// `state::paths` (platform variable first, the other as fallback), and this
/// module reads it instead of keeping a second copy with its own order.
fn default_home() -> PathBuf {
    crate::state::home_dir()
}

/// The sidecar's wire identity for one configured provider: the npm
/// family the catalog recorded, never the catalog's own id. A provider
/// the owner configured by hand carries no npm, so its id is the key —
/// the name `settings.setup` asked for and the only one the sidecar can
/// resolve it by. An npm this build does not embed also keeps the id, so
/// the sidecar's `unknown provider` sentence names what was configured.
/// The provider families the bundled sidecar embeds, each as
/// `@ai-sdk/<family>` in `sidecar/package.json`. The one Rust
/// copy of that set: the wire-key mapping below derives from it
/// and the bundle test iterates it, so adding a provider touches
/// `package.json`, this list and nothing else.
pub const SIDECAR_PROVIDER_FAMILIES: [&str; 12] = [
    "anthropic",
    "cerebras",
    "cohere",
    "deepinfra",
    "gateway",
    "google",
    "groq",
    "mistral",
    "openai",
    "openai-compatible",
    "togetherai",
    "xai",
];

pub fn sidecar_provider_key(npm: Option<&str>, provider_id: &str) -> String {
    let family = npm.and_then(|npm| npm.strip_prefix("@ai-sdk/"));
    match family {
        Some(family) if SIDECAR_PROVIDER_FAMILIES.contains(&family) => family.to_owned(),
        _ => provider_id.to_owned(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::sidecar_provider_key;

    #[test]
    fn the_wire_key_is_the_npm_family_not_the_catalog_id() {
        assert_eq!(
            sidecar_provider_key(Some("@ai-sdk/openai-compatible"), "stepfun-ai"),
            "openai-compatible"
        );
        assert_eq!(
            sidecar_provider_key(Some("@ai-sdk/gateway"), "test-provider"),
            "gateway"
        );
        assert_eq!(
            sidecar_provider_key(Some("@ai-sdk/openai"), "openai"),
            "openai"
        );
    }

    #[test]
    fn a_hand_configured_provider_keeps_its_own_id() {
        assert_eq!(sidecar_provider_key(None, "mock"), "mock");
        assert_eq!(
            sidecar_provider_key(Some("@openrouter/ai-sdk-provider"), "openrouter"),
            "openrouter",
            "an npm this build does not embed keeps the id, so the sidecar can name it"
        );
        assert_eq!(
            sidecar_provider_key(Some("@ai-sdk/provider-utils"), "utils"),
            "utils",
            "a bundled non-provider @ai-sdk package is not a family either"
        );
    }
}
